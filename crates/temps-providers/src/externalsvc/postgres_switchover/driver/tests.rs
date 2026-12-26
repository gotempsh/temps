// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The switchover driver against a scripted host: which step runs, in what
//! order, and whether the fence is lifted on every way out.

use std::collections::VecDeque;
use std::sync::Mutex;

use super::super::command::OperationRefusal;
use super::*;

/// A command that never reached the monitor or the member.
fn not_started(reason: &str) -> CommandError {
    CommandError::NotStarted {
        command: "the call".to_string(),
        reason: reason.to_string(),
    }
}

/// A command whose answer was lost.
fn lost(reason: &str) -> CommandError {
    CommandError::OutcomeUnknown {
        command: "the call".to_string(),
        reason: reason.to_string(),
    }
}

fn node(id: i64, name: &str, reported: &str, goal: &str) -> MonitorNode {
    MonitorNode {
        nodeid: id,
        nodename: name.to_string(),
        nodehost: "10.0.0.1".to_string(),
        nodeport: 6000 + id as i32,
        reported_state: reported.to_string(),
        goal_state: goal.to_string(),
        health: 1,
        formation: "default".to_string(),
        candidate_priority: 50,
        replication_quorum: true,
        replication_state: String::new(),
        reported_lsn: Some(0x3000_0000),
        seconds_since_report: 1,
    }
}

fn protected() -> Vec<MonitorNode> {
    let mut primary = node(1, "pg-1", "primary", "primary");
    primary.replication_state = "sync".to_string();
    vec![primary, node(2, "pg-2", "secondary", "secondary")]
}

/// The F-ha-21 state: the primary left synchronous mode.
fn primary_left_sync() -> Vec<MonitorNode> {
    let mut nodes = protected();
    nodes[0].reported_state = "wait_primary".to_string();
    nodes[0].goal_state = "wait_primary".to_string();
    nodes
}

fn promoting() -> Vec<MonitorNode> {
    vec![
        node(1, "pg-1", "primary", "draining"),
        node(2, "pg-2", "secondary", "prepare_promotion"),
    ]
}

fn promoted() -> Vec<MonitorNode> {
    vec![
        node(1, "pg-1", "demoted", "catchingup"),
        node(2, "pg-2", "wait_primary", "wait_primary"),
    ]
}

/// F-ha-21: the old primary in `wait_primary` assigned `demote_timeout`.
fn stuck() -> Vec<MonitorNode> {
    vec![
        node(1, "pg-1", "wait_primary", "demote_timeout"),
        node(2, "pg-2", "stop_replication", "stop_replication"),
    ]
}

fn ok(stdout: &str) -> Result<ScriptOutput, CommandError> {
    Ok(ScriptOutput {
        exit_code: 0,
        stdout: stdout.to_string(),
        stderr: String::new(),
    })
}

/// A host whose answers are queued; the last answer of a queue repeats.
struct Scripted {
    monitor: Mutex<VecDeque<Result<Vec<MonitorNode>, CommandError>>>,
    fence: Mutex<VecDeque<Result<ScriptOutput, CommandError>>>,
    catch_up: Mutex<VecDeque<Result<ScriptOutput, CommandError>>>,
    unfence: Mutex<VecDeque<Result<ScriptOutput, CommandError>>>,
    standby_lift: Mutex<VecDeque<Result<ScriptOutput, CommandError>>>,
    promotion: Mutex<VecDeque<Result<bool, CommandError>>>,
    calls: Mutex<Vec<String>>,
    /// How long each monitor read takes to answer.
    monitor_delay: Mutex<Duration>,
}

fn next<T: Clone>(queue: &Mutex<VecDeque<T>>) -> T {
    let mut queue = queue.lock().unwrap();
    if queue.len() > 1 {
        queue.pop_front().unwrap()
    } else {
        queue.front().cloned().expect("an answer is scripted")
    }
}

impl Scripted {
    fn new(monitor: Vec<Vec<MonitorNode>>) -> Self {
        Self {
            monitor: Mutex::new(monitor.into_iter().map(Ok).collect()),
            fence: Mutex::new([ok("temps-fence:2:0/30000100\n")].into()),
            catch_up: Mutex::new([ok("temps-catchup:t:0/30000100\n")].into()),
            unfence: Mutex::new([ok("temps-unfenced\n")].into()),
            standby_lift: Mutex::new([ok("temps-standby:unfenced\n")].into()),
            promotion: Mutex::new([Ok(true)].into()),
            calls: Mutex::new(Vec::new()),
            monitor_delay: Mutex::new(Duration::ZERO),
        }
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn record(&self, call: String) {
        self.calls.lock().unwrap().push(call);
    }
}

#[async_trait::async_trait]
impl SwitchoverHost for Scripted {
    async fn monitor_nodes(&self) -> Result<Vec<MonitorNode>, CommandError> {
        self.record("monitor".to_string());
        // The rows are as of when the read began; the answer comes later.
        let rows = next(&self.monitor);
        let delay = *self.monitor_delay.lock().unwrap();
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        rows
    }

    async fn run_in_member(
        &self,
        nodename: &str,
        operation: &ServiceOperation,
    ) -> Result<ScriptOutput, CommandError> {
        let (kind, queue) = match operation {
            ServiceOperation::FencePrimary { .. } => ("fence", &self.fence),
            ServiceOperation::LiftPrimaryFence { .. } => ("unfence", &self.unfence),
            ServiceOperation::LiftStandbyFence { .. } => ("lift-standby", &self.standby_lift),
            ServiceOperation::CheckStandbyCatchUp { .. } => ("catch-up", &self.catch_up),
            other => panic!("unexpected operation: {other:?}"),
        };
        self.record(format!("{kind}:{nodename}"));
        next(queue)
    }

    async fn perform_promotion(
        &self,
        formation: &str,
        nodename: &str,
    ) -> Result<bool, CommandError> {
        self.record(format!("promote:{formation}/{nodename}"));
        next(&self.promotion)
    }

    fn fence_token(&self) -> FenceToken {
        FenceToken::default()
    }
}

fn fast() -> SwitchoverTimings {
    SwitchoverTimings {
        step: Duration::from_secs(1),
        catch_up: Duration::from_millis(50),
        poll: Duration::from_millis(1),
        promotion: Duration::from_millis(50),
        promotion_outcome_settles: Duration::ZERO,
        rejoin: Duration::from_millis(50),
    }
}

async fn start(host: &Scripted) -> Result<SwitchoverStarted, SwitchoverError> {
    start_switchover(host, "pg-2", |n| n == "pg-2", &fast(), &|_| {}).await
}

#[tokio::test]
async fn a_switchover_fences_waits_for_the_target_then_promotes() {
    let host = Scripted::new(vec![protected()]);
    let started = start(&host).await.expect("started");
    assert_eq!(
        host.calls(),
        [
            "monitor",
            "lift-standby:pg-2",
            "fence:pg-1",
            "monitor",
            "catch-up:pg-1",
            "monitor",
            "promote:default/pg-2"
        ]
    );
    assert_eq!(started.primary, "pg-1");
    assert_eq!(started.target, "pg-2");
    assert_eq!(started.fence_lsn, 0x3000_0100);
    assert_eq!(started.sessions_ended, 2);
}

/// The target reaches the fence position, but meanwhile the monitor
/// stopped allowing its promotion (its candidate priority set to 0): no
/// promotion is asked for, and the fence is lifted from the primary, which
/// the monitor still shows as the settled primary.
#[tokio::test]
async fn a_target_that_loses_its_candidacy_during_the_catch_up_is_not_promoted() {
    let mut excluded = protected();
    excluded[1].candidate_priority = 0;
    let host = Scripted::new(vec![protected(), protected(), excluded]);
    let error = start(&host).await.expect_err("not promoted");
    assert!(
        matches!(
            &error,
            SwitchoverError::Failed {
                stage: SwitchoverStage::Promote,
                primary_after: PrimaryAfterFailure::WritableAgain,
                ..
            }
        ),
        "{error}"
    );
    let calls = host.calls();
    assert!(
        !calls.iter().any(|c| c.starts_with("promote:")),
        "{calls:?}"
    );
    assert_eq!(
        calls,
        [
            "monitor",
            "lift-standby:pg-2",
            "fence:pg-1",
            "monitor",
            "catch-up:pg-1",
            "monitor",
            "monitor",
            "unfence:pg-1"
        ]
    );
}

#[tokio::test]
async fn the_stages_are_reported_in_order() {
    let host = Scripted::new(vec![protected()]);
    let seen = Mutex::new(Vec::new());
    start_switchover(&host, "pg-2", |n| n == "pg-2", &fast(), &|stage| {
        seen.lock().unwrap().push(stage)
    })
    .await
    .expect("started");
    assert_eq!(
        *seen.lock().unwrap(),
        [
            SwitchoverStage::Preflight,
            SwitchoverStage::Fence,
            SwitchoverStage::CatchUp,
            SwitchoverStage::Promote
        ]
    );
}

#[tokio::test]
async fn a_refused_preflight_changes_nothing() {
    let host = Scripted::new(vec![primary_left_sync()]);
    let error = start(&host).await.expect_err("refused");
    assert!(
        matches!(
            error,
            SwitchoverError::Refused(SwitchoverRefusal::NoSettledPrimary { .. })
        ),
        "{error}"
    );
    assert_eq!(host.calls(), ["monitor"]);
}

/// F-ha-21's trigger after the fence: the monitor moved the primary to
/// `wait_primary`. The switchover stops before any promotion and the
/// primary is writable again.
#[tokio::test]
async fn a_primary_leaving_synchronous_mode_during_the_fence_aborts_and_unfences() {
    let host = Scripted::new(vec![protected(), primary_left_sync()]);
    let error = start(&host).await.expect_err("aborted");
    let SwitchoverError::Failed {
        stage,
        primary_after,
        reason,
        ..
    } = error
    else {
        panic!("expected a failure, got {error}");
    };
    assert_eq!(stage, SwitchoverStage::Fence);
    assert_eq!(primary_after, PrimaryAfterFailure::WritableAgain);
    assert!(reason.contains("wait_primary"), "{reason}");
    // The recheck read, then the read that confirms the primary may write.
    assert_eq!(
        host.calls(),
        [
            "monitor",
            "lift-standby:pg-2",
            "fence:pg-1",
            "monitor",
            "monitor",
            "unfence:pg-1"
        ]
    );
}

/// After the fence the primary's replication may read asynchronous, which
/// the catch-up wait covers, but the target must still be one the monitor
/// may promote: one whose candidate priority dropped to 0 is refused, and
/// the fence lifted, since the same primary is still the only writer.
#[tokio::test]
async fn a_target_the_monitor_may_no_longer_promote_is_refused_after_the_fence() {
    let mut after = protected();
    after[0].replication_state = "async".to_string();
    after[1].candidate_priority = 0;
    let host = Scripted::new(vec![protected(), after]);
    let error = start(&host).await.expect_err("refused");
    let SwitchoverError::Failed {
        stage,
        primary_after,
        reason,
        ..
    } = error
    else {
        panic!("expected a failure, got {error}");
    };
    assert_eq!(stage, SwitchoverStage::Fence);
    assert_eq!(primary_after, PrimaryAfterFailure::WritableAgain);
    assert!(reason.contains("candidate priority 0"), "{reason}");
    assert!(
        !host.calls().iter().any(|c| c.starts_with("promote")),
        "{:?}",
        host.calls()
    );
}

/// The monitor made another member primary while Temps fenced `pg-1`: the
/// fence position bounds only `pg-1`'s writes, so promoting the target over
/// the new primary could lose what that one acknowledged. Refused, and
/// `pg-1`'s fence kept, since it is no longer the primary.
#[tokio::test]
async fn a_different_primary_after_the_fence_is_refused() {
    let mut other = node(3, "pg-3", "primary", "primary");
    other.replication_state = "async".to_string();
    let after = vec![
        node(1, "pg-1", "demoted", "demoted"),
        node(2, "pg-2", "secondary", "secondary"),
        other,
    ];
    let host = Scripted::new(vec![protected(), after]);
    let error = start(&host).await.expect_err("refused");
    let SwitchoverError::Failed {
        stage,
        primary_after,
        reason,
        ..
    } = error
    else {
        panic!("expected a failure, got {error}");
    };
    assert_eq!(stage, SwitchoverStage::Fence);
    assert!(reason.contains("pg-3"), "{reason}");
    assert!(
        matches!(primary_after, PrimaryAfterFailure::KeptReadOnly { .. }),
        "{primary_after:?}"
    );
    assert!(
        !host
            .calls()
            .iter()
            .any(|c| c.starts_with("promote") || c.starts_with("unfence")),
        "{:?}",
        host.calls()
    );
}

/// Another promotion started while Temps fenced the primary: the monitor is
/// replacing it, so lifting the fence would let it acknowledge writes the
/// new primary never gets. The fence stays, and the failure says why.
#[tokio::test]
async fn a_promotion_underway_during_the_fence_keeps_it() {
    let host = Scripted::new(vec![protected(), promoting()]);
    let error = start(&host).await.expect_err("aborted");
    let SwitchoverError::Failed {
        stage,
        primary_after,
        ..
    } = error
    else {
        panic!("expected a failure, got {error}");
    };
    assert_eq!(stage, SwitchoverStage::Fence);
    assert!(
        matches!(&primary_after, PrimaryAfterFailure::KeptReadOnly { reason } if reason.contains("prepare_promotion")),
        "{primary_after:?}"
    );
    assert!(
        !host.calls().iter().any(|c| c.starts_with("unfence")),
        "{:?}",
        host.calls()
    );
}

/// A fence that failed part way is undone only once the monitor can be
/// read and confirms the primary may write: unread, it stays.
#[tokio::test]
async fn a_failed_fence_is_kept_while_the_monitor_cannot_be_read() {
    let host = Scripted::new(vec![protected()]);
    *host.monitor.lock().unwrap() = [Ok(protected()), Err(not_started("monitor down"))].into();
    *host.fence.lock().unwrap() = [Ok(ScriptOutput {
        exit_code: 6,
        stdout: String::new(),
        stderr: "temps: ended sessions had not exited within 5s".to_string(),
    })]
    .into();
    let error = start(&host).await.expect_err("failed");
    assert!(
        matches!(
            &error,
            SwitchoverError::Failed { primary_after: PrimaryAfterFailure::KeptReadOnly { reason }, .. }
                if reason.contains("monitor down")
        ),
        "{error}"
    );
    assert_eq!(
        host.calls(),
        ["monitor", "lift-standby:pg-2", "fence:pg-1", "monitor"]
    );
}

#[tokio::test]
async fn a_failed_fence_is_lifted() {
    let host = Scripted::new(vec![protected()]);
    *host.fence.lock().unwrap() = [Ok(ScriptOutput {
        exit_code: 3,
        stdout: String::new(),
        stderr: "temps: read-only mode did not take effect within 5s".to_string(),
    })]
    .into();
    let error = start(&host).await.expect_err("failed");
    assert!(
        matches!(
            &error,
            SwitchoverError::Failed { stage: SwitchoverStage::Fence, reason, primary_after: PrimaryAfterFailure::WritableAgain, .. }
                if reason.contains("did not take effect")
        ),
        "{error}"
    );
    assert_eq!(
        host.calls(),
        [
            "monitor",
            "lift-standby:pg-2",
            "fence:pg-1",
            "monitor",
            "unfence:pg-1"
        ]
    );
}

#[tokio::test]
async fn a_target_that_never_catches_up_is_not_promoted() {
    let host = Scripted::new(vec![protected()]);
    *host.catch_up.lock().unwrap() = [ok("temps-catchup:f:0/30000000\n")].into();
    let error = start(&host).await.expect_err("never caught up");
    assert!(
        matches!(
            &error,
            SwitchoverError::Failed { stage: SwitchoverStage::CatchUp, reason, primary_after: PrimaryAfterFailure::WritableAgain, .. }
                if reason.contains("0/30000100") && reason.contains("flushed up to 0/30000000")
        ),
        "{error}"
    );
    let calls = host.calls();
    assert!(!calls.iter().any(|c| c.starts_with("promote")), "{calls:?}");
    assert_eq!(calls.last().map(String::as_str), Some("unfence:pg-1"));
}

#[tokio::test]
async fn a_target_that_catches_up_on_a_later_check_is_promoted() {
    let host = Scripted::new(vec![protected()]);
    *host.catch_up.lock().unwrap() = [
        ok("temps-catchup:none:\n"),
        ok("temps-catchup:f:0/30000000\n"),
        ok("temps-catchup:t:0/30000100\n"),
    ]
    .into();
    let started = start(&host).await.expect("started");
    assert_eq!(started.target_flushed, 0x3000_0100);
    assert_eq!(
        host.calls()
            .iter()
            .filter(|c| c.starts_with("catch-up"))
            .count(),
        3
    );
}

#[tokio::test]
async fn a_lost_promotion_answer_keeps_the_fence_when_the_monitor_is_promoting() {
    let host = Scripted::new(vec![protected(), protected(), protected(), promoting()]);
    *host.promotion.lock().unwrap() = [Err(lost("connection reset"))].into();
    start(&host).await.expect("the monitor took it");
    assert!(
        !host.calls().iter().any(|c| c.starts_with("unfence")),
        "{:?}",
        host.calls()
    );
}

#[tokio::test]
async fn a_lost_promotion_answer_keeps_the_fence_until_supervision_finds_out() {
    let host = Scripted::new(vec![protected()]);
    *host.monitor.lock().unwrap() = [
        Ok(protected()),
        Ok(protected()),
        Ok(protected()),
        Err(not_started("monitor connection refused")),
        Ok(promoted()),
    ]
    .into();
    *host.promotion.lock().unwrap() = [Err(lost("connection reset"))].into();
    let started = start(&host)
        .await
        .expect("the outcome is unknown, not refused");
    assert!(
        !host.calls().iter().any(|c| c.starts_with("unfence")),
        "{:?}",
        host.calls()
    );
    let why = started.unconfirmed.clone().expect("marked unconfirmed");
    assert!(why.contains("connection reset"), "{why}");

    // Supervision then reads the monitor: here the promotion went ahead.
    assert_eq!(
        supervise_promotion(&host, &started, &fast()).await,
        PromotionEnd::Completed
    );
    assert!(!host.calls().iter().any(|c| c.starts_with("unfence")));
}

#[tokio::test(start_paused = true)]
async fn an_unconfirmed_promotion_is_unfenced_only_once_the_monitor_shows_it_abandoned() {
    let host = Scripted::new(vec![protected()]);
    *host.monitor.lock().unwrap() = [
        Ok(protected()),
        Ok(protected()),
        Ok(protected()),
        Err(not_started("monitor connection refused")),
        Err(not_started("monitor connection refused")),
        Ok(protected()),
    ]
    .into();
    *host.promotion.lock().unwrap() = [Err(lost("connection reset"))].into();
    let started = start(&host)
        .await
        .expect("the outcome is unknown, not refused");
    let timings = SwitchoverTimings {
        promotion: Duration::from_secs(60),
        ..fast()
    };
    let end = supervise_promotion(&host, &started, &timings).await;
    assert!(matches!(end, PromotionEnd::Abandoned { .. }), "{end:?}");
    // Two failed reads keep the fence; only the read that shows the old
    // primary kept as primary lifts it.
    let calls = host.calls();
    let promote = calls
        .iter()
        .position(|c| c.starts_with("promote:"))
        .expect("promoted");
    assert_eq!(
        calls[promote + 1..],
        ["monitor", "monitor", "monitor", "unfence:pg-1"],
        "{calls:?}"
    );
}

/// A promotion call whose answer was lost may still be running on the
/// monitor, and commit, after Temps stopped waiting: a monitor read that
/// shows no promotion yet proves nothing until the monitor's statement
/// timeout has surely passed. Here the first reads show the cluster as it
/// was, then the promotion: the fence is never lifted.
#[tokio::test(start_paused = true)]
async fn a_lost_promotion_answer_is_not_taken_as_abandoned_while_the_call_may_still_commit() {
    let host = Scripted::new(vec![
        protected(),
        protected(),
        protected(),
        promoting(),
        promoted(),
    ]);
    *host.promotion.lock().unwrap() = [Err(lost("connection reset"))].into();
    let timings = SwitchoverTimings {
        promotion: Duration::from_secs(60),
        promotion_outcome_settles: Duration::from_secs(15),
        ..fast()
    };
    let started = start_switchover(&host, "pg-2", |n| n == "pg-2", &timings, &|_| {})
        .await
        .expect("the outcome is unknown, not refused");
    assert!(started.unconfirmed.is_some());
    assert_eq!(
        supervise_promotion(&host, &started, &timings).await,
        PromotionEnd::Completed
    );
    assert!(
        !host.calls().iter().any(|c| c.starts_with("unfence")),
        "{:?}",
        host.calls()
    );
}

/// After a lost promotion answer, only a monitor read that *began* once
/// the call's outcome is final may show it abandoned: a slow read that
/// began earlier can carry rows from before the promotion committed,
/// however late it answers. Here each read takes 10 s and the outcome is
/// final 15 s in: the read that began at 0 s and the one that began at
/// about 10 s (answering after the cutoff) do not lift the fence; the one
/// that began after it does.
#[tokio::test(start_paused = true)]
async fn only_a_read_begun_after_the_cutoff_shows_a_lost_promotion_abandoned() {
    let host = Scripted::new(vec![protected()]);
    *host.promotion.lock().unwrap() = [Err(lost("connection reset"))].into();
    let timings = SwitchoverTimings {
        step: Duration::from_secs(30),
        promotion: Duration::from_secs(120),
        promotion_outcome_settles: Duration::from_secs(15),
        ..fast()
    };
    let started = start_switchover(&host, "pg-2", |n| n == "pg-2", &timings, &|_| {})
        .await
        .expect("the outcome is unknown, not refused");
    *host.monitor_delay.lock().unwrap() = Duration::from_secs(10);
    let end = supervise_promotion(&host, &started, &timings).await;
    assert!(matches!(end, PromotionEnd::Abandoned { .. }), "{end:?}");
    let calls = host.calls();
    let promote = calls
        .iter()
        .position(|c| c.starts_with("promote:"))
        .expect("promoted");
    assert_eq!(
        calls[promote + 1..],
        ["monitor", "monitor", "monitor", "unfence:pg-1"],
        "{calls:?}"
    );
}

/// A fence that never reached the member changed nothing: no undo runs
/// (an undo could reset a read-only mode Temps did not set), and the
/// primary is reported untouched.
#[tokio::test]
async fn a_fence_that_never_ran_leaves_the_primary_untouched() {
    let host = Scripted::new(vec![protected()]);
    *host.fence.lock().unwrap() = [Err(not_started("node busy"))].into();
    let error = start(&host).await.expect_err("failed");
    assert!(
        matches!(
            &error,
            SwitchoverError::Failed {
                stage: SwitchoverStage::Fence,
                primary_after: PrimaryAfterFailure::Untouched,
                ..
            }
        ),
        "{error}"
    );
    assert_eq!(host.calls(), ["monitor", "lift-standby:pg-2", "fence:pg-1"]);
}

/// A fence that did not answer within its bound may still be applying: an
/// unfence now could run first and be overtaken by it, leaving the primary
/// read-only while Temps reports it writable. The fence is kept, and said
/// to be; the write guard lifts it once the monitor confirms the primary.
#[tokio::test]
async fn a_fence_whose_answer_was_lost_is_kept_rather_than_raced() {
    let host = Scripted::new(vec![protected()]);
    *host.fence.lock().unwrap() = [Err(lost("no answer within 15s"))].into();
    let error = start(&host).await.expect_err("failed");
    let SwitchoverError::Failed {
        stage,
        primary_after,
        ..
    } = error
    else {
        panic!("expected a failure, got {error}");
    };
    assert_eq!(stage, SwitchoverStage::Fence);
    assert!(
        matches!(&primary_after, PrimaryAfterFailure::KeptReadOnly { reason } if reason.contains("may still be applying")),
        "{primary_after:?}"
    );
    assert_eq!(host.calls(), ["monitor", "lift-standby:pg-2", "fence:pg-1"]);
}

#[tokio::test]
async fn a_refused_promotion_is_lifted() {
    let host = Scripted::new(vec![protected()]);
    *host.promotion.lock().unwrap() = [Err(CommandError::Refused {
        command: "perform_promotion".to_string(),
        reason: "cannot fail over: primary node is not in a stable state".to_string(),
    })]
    .into();
    let error = start(&host).await.expect_err("refused by the monitor");
    assert!(
        matches!(
            &error,
            SwitchoverError::Failed {
                stage: SwitchoverStage::Promote,
                primary_after: PrimaryAfterFailure::WritableAgain,
                ..
            }
        ),
        "{error}"
    );
    assert_eq!(
        host.calls().last().map(String::as_str),
        Some("unfence:pg-1")
    );
}

#[tokio::test]
async fn a_fence_that_cannot_be_lifted_says_the_primary_is_read_only() {
    let host = Scripted::new(vec![protected()]);
    *host.promotion.lock().unwrap() = [Ok(false)].into();
    *host.unfence.lock().unwrap() = [Err(not_started("agent unreachable"))].into();
    let error = start(&host).await.expect_err("failed");
    let SwitchoverError::Failed { primary_after, .. } = error else {
        panic!("expected a failure");
    };
    assert!(
        matches!(&primary_after, PrimaryAfterFailure::StillReadOnly { reason } if reason.contains("agent unreachable")),
        "{primary_after:?}"
    );
    let advice = primary_after.describe("pg-1");
    assert!(advice.contains("READ-ONLY"), "{advice}");
    // The fence is a pg_hba.conf block as well as the setting: the advice
    // removes the block and puts back the value it recorded, rather than a
    // bare reset that leaves logins rejected and drops an operator's own
    // setting.
    assert!(
        advice.contains("# temps-fence begin") && advice.contains("prior-read-only"),
        "{advice}"
    );
    assert!(!advice.contains("Run `ALTER SYSTEM RESET"), "{advice}");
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

#[tokio::test]
async fn supervision_ends_when_the_target_takes_writes() {
    let host = Scripted::new(vec![promoting(), promoted()]);
    assert_eq!(
        supervise_promotion(&host, &started(), &fast()).await,
        PromotionEnd::Completed
    );
}

#[tokio::test]
async fn an_undone_promotion_lifts_the_fence() {
    let host = Scripted::new(vec![protected()]);
    assert_eq!(
        supervise_promotion(&host, &started(), &fast()).await,
        PromotionEnd::Abandoned {
            primary_after: PrimaryAfterFailure::WritableAgain
        }
    );
    assert_eq!(host.calls(), ["monitor", "unfence:pg-1"]);
}

/// A re-fence whose answer was lost may still be waiting for the member's
/// fence lock and apply after the rollback lifts the fence: the lift is not
/// reported as the primary writable again, and the console says why.
#[tokio::test(start_paused = true)]
async fn a_lift_after_a_re_fence_whose_answer_was_lost_is_not_reported_final() {
    let mut reads: VecDeque<Result<Vec<MonitorNode>, CommandError>> =
        std::iter::repeat_with(|| Ok(stuck())).take(14).collect();
    reads.push_back(Ok(protected()));
    let host = Scripted::new(vec![]);
    *host.monitor.lock().unwrap() = reads;
    *host.fence.lock().unwrap() = [Err(lost("no answer within 15s"))].into();
    let timings = SwitchoverTimings {
        promotion: Duration::from_secs(60),
        ..fast()
    };
    let end = supervise_promotion(&host, &started(), &timings).await;
    let calls = host.calls();
    assert!(calls.iter().any(|c| c == "fence:pg-1"), "{calls:?}");
    assert_eq!(calls.last().map(String::as_str), Some("unfence:pg-1"));
    let PromotionEnd::Abandoned { primary_after } = end else {
        panic!("expected an abandoned promotion: {end:?}");
    };
    assert!(
        matches!(&primary_after, PrimaryAfterFailure::MayBeFencedAgain { reason }
            if reason.contains("no answer within 15s")),
        "{primary_after:?}"
    );
    assert!(primary_after.describe("pg-1").contains("READ-ONLY"));
}

/// The F-ha-21 keeper: stuck writable while the monitor demotes it. The
/// fence is applied again, never lifted, and the end is reported.
#[tokio::test(start_paused = true)]
async fn a_stuck_old_primary_is_fenced_again_and_never_lifted() {
    let host = Scripted::new(vec![stuck()]);
    let timings = SwitchoverTimings {
        promotion: Duration::from_secs(12),
        ..fast()
    };
    let end = supervise_promotion(&host, &started(), &timings).await;
    assert!(
        matches!(&end, PromotionEnd::Stalled { last_seen } if last_seen.contains("pg-1 wait_primary -> demote_timeout")),
        "{end:?}"
    );
    let calls = host.calls();
    assert!(
        calls.iter().filter(|c| *c == "fence:pg-1").count() >= 2,
        "{calls:?}"
    );
    assert!(!calls.iter().any(|c| c.starts_with("unfence")), "{calls:?}");
}

/// F-ha-22: a target still carrying the fence of a switchover that demoted
/// it is unfenced during the preflight, before the primary is touched, so
/// it takes writes the moment it is promoted.
#[tokio::test]
async fn an_earlier_fence_on_the_target_is_lifted_before_the_primary_is_fenced() {
    let host = Scripted::new(vec![protected()]);
    *host.standby_lift.lock().unwrap() = [ok("temps-standby:lifted\n")].into();
    start(&host).await.expect("started");
    assert_eq!(
        host.calls(),
        [
            "monitor",
            "lift-standby:pg-2",
            "fence:pg-1",
            "monitor",
            "catch-up:pg-1",
            "monitor",
            "promote:default/pg-2"
        ]
    );
}

/// A target whose earlier fence could not be lifted (or that is not in
/// recovery) is not promoted: it would refuse every write. The primary has
/// not been touched yet.
#[tokio::test]
async fn a_target_whose_earlier_fence_cannot_be_lifted_is_refused_before_the_primary_is_touched() {
    for answer in [
        Err(not_started("the member's agent is unreachable")),
        ok("temps-standby:primary\n"),
        ok("temps-standby:newer\n"),
    ] {
        let host = Scripted::new(vec![protected()]);
        *host.standby_lift.lock().unwrap() = [answer.clone()].into();
        let error = start(&host).await.expect_err("refused");
        assert!(
            matches!(
                error,
                SwitchoverError::Refused(SwitchoverRefusal::TargetStillFenced { ref target, .. })
                    if target == "pg-2"
            ),
            "{answer:?}: {error}"
        );
        assert_eq!(host.calls(), ["monitor", "lift-standby:pg-2"], "{answer:?}");
    }
}

/// A member's node that does not run a step (its host policy, an older agent)
/// is a refusal that says so, on the target and on the primary: nothing was
/// changed, and it is not a fence that could not be lifted.
#[tokio::test]
async fn a_node_that_turns_a_step_down_refuses_the_switchover_with_its_reason() {
    let refusal = OperationRefusal::AgentOutdated {
        node: "worker-1".to_string(),
        operation: "fence_primary",
    };
    let turned_down = || {
        Err(CommandError::TurnedDown {
            command: "the call".to_string(),
            refusal: refusal.clone(),
        })
    };
    for (on_target, member, calls) in [
        (true, "pg-2", vec!["monitor", "lift-standby:pg-2"]),
        (
            false,
            "pg-1",
            vec!["monitor", "lift-standby:pg-2", "fence:pg-1"],
        ),
    ] {
        let host = Scripted::new(vec![protected()]);
        let queue = if on_target {
            &host.standby_lift
        } else {
            &host.fence
        };
        *queue.lock().unwrap() = [turned_down()].into();
        let error = start(&host).await.expect_err("refused");
        assert!(
            matches!(
                &error,
                SwitchoverError::Refused(SwitchoverRefusal::OperationRefused {
                    member: refused,
                    refusal: kept,
                    lifted_from: None,
                }) if refused == member && *kept == refusal
            ),
            "{error}"
        );
        assert_eq!(host.calls(), calls);
    }
}

fn outdated_agent() -> Result<ScriptOutput, CommandError> {
    Err(CommandError::TurnedDown {
        command: "the call".to_string(),
        refusal: OperationRefusal::AgentOutdated {
            node: "worker-1".to_string(),
            operation: "check_standby_catch_up",
        },
    })
}

/// The primary's node refuses its fence after the target's earlier one was
/// lifted: the refusal says so.
#[tokio::test]
async fn a_refusal_on_the_primary_names_the_fence_already_lifted_from_the_target() {
    let host = Scripted::new(vec![protected()]);
    *host.standby_lift.lock().unwrap() = [ok("temps-standby:lifted\n")].into();
    *host.fence.lock().unwrap() = [outdated_agent()].into();
    let error = start(&host).await.expect_err("refused");
    assert!(
        matches!(
            &error,
            SwitchoverError::Refused(SwitchoverRefusal::OperationRefused {
                member,
                lifted_from: Some(target),
                ..
            }) if member == "pg-1" && target == "pg-2"
        ),
        "{error:?}"
    );
}

/// A refused catch-up check is asked for once: the primary is writable again
/// right away, not after the catch-up deadline.
#[tokio::test]
async fn a_refused_catch_up_check_lifts_the_fence_without_asking_again() {
    let host = Scripted::new(vec![protected()]);
    *host.catch_up.lock().unwrap() = [outdated_agent()].into();
    let error = start(&host).await.expect_err("stopped");
    assert!(
        matches!(
            &error,
            SwitchoverError::Failed {
                stage: SwitchoverStage::CatchUp,
                primary_after: PrimaryAfterFailure::WritableAgain,
                reason,
                ..
            } if reason.contains("worker-1") && reason.contains("update the node's agent")
        ),
        "{error:?}"
    );
    let calls = host.calls();
    assert_eq!(
        calls.iter().filter(|c| *c == "catch-up:pg-1").count(),
        1,
        "{calls:?}"
    );
    assert!(calls.iter().any(|c| c == "unfence:pg-1"), "{calls:?}");
}

fn back_as_standby_rows() -> Vec<MonitorNode> {
    vec![
        node(1, "pg-1", "catchingup", "catchingup"),
        node(2, "pg-2", "wait_primary", "wait_primary"),
    ]
}

/// F-ha-22: once the promotion is done, the old primary's fence is lifted
/// as soon as the monitor shows it back as a standby, not before: while
/// it is still being demoted, nothing is run in it.
#[tokio::test]
async fn the_old_primary_fence_is_lifted_once_the_monitor_shows_it_back_as_a_standby() {
    let host = Scripted::new(vec![promoted(), back_as_standby_rows()]);
    *host.standby_lift.lock().unwrap() = [ok("temps-standby:lifted\n")].into();
    let timings = SwitchoverTimings {
        rejoin: Duration::from_secs(5),
        ..fast()
    };
    let end = lift_fence_once_standby(&host, "pg-1", &timings).await;
    assert_eq!(end, OldPrimaryFence::Lifted);
    assert_eq!(host.calls(), ["monitor", "monitor", "lift-standby:pg-1"]);
}

/// A lift that fails (PostgreSQL restarting as a standby) is tried again;
/// one that finds the member promoted again since leaves its fence to the
/// write guard; one that finds no fence reports that.
#[tokio::test]
async fn the_old_primary_lift_retries_failures_and_never_lifts_a_primary() {
    let timings = SwitchoverTimings {
        rejoin: Duration::from_secs(5),
        ..fast()
    };
    let host = Scripted::new(vec![back_as_standby_rows()]);
    *host.standby_lift.lock().unwrap() = [
        Ok(ScriptOutput {
            exit_code: 2,
            stdout: String::new(),
            stderr: "the database system is starting up".to_string(),
        }),
        ok("temps-standby:lifted\n"),
    ]
    .into();
    assert_eq!(
        lift_fence_once_standby(&host, "pg-1", &timings).await,
        OldPrimaryFence::Lifted
    );
    assert_eq!(
        host.calls(),
        [
            "monitor",
            "lift-standby:pg-1",
            "monitor",
            "lift-standby:pg-1"
        ]
    );

    for (answer, expected) in [
        ("temps-standby:primary\n", OldPrimaryFence::NotStandby),
        ("temps-standby:unfenced\n", OldPrimaryFence::NoFence),
        ("temps-standby:newer\n", OldPrimaryFence::Newer),
    ] {
        let host = Scripted::new(vec![back_as_standby_rows()]);
        *host.standby_lift.lock().unwrap() = [ok(answer)].into();
        assert_eq!(
            lift_fence_once_standby(&host, "pg-1", &timings).await,
            expected,
            "{answer:?}"
        );
        assert_eq!(host.calls(), ["monitor", "lift-standby:pg-1"]);
    }
}

/// An old primary the monitor never shows back as a standby keeps its
/// fence, and the outcome says why; nothing is run in it.
#[tokio::test(start_paused = true)]
async fn an_old_primary_that_never_comes_back_keeps_its_fence_and_says_why() {
    let host = Scripted::new(vec![promoted()]);
    let end = lift_fence_once_standby(&host, "pg-1", &fast()).await;
    let OldPrimaryFence::Kept { reason } = &end else {
        panic!("{end:?}");
    };
    assert!(reason.contains("pg-1 demoted -> catchingup"), "{reason}");
    assert!(
        host.calls().iter().all(|c| c == "monitor"),
        "{:?}",
        host.calls()
    );
    assert!(end.describe("pg-1").contains("refuses app connections"));
}
