// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The switchover driver against a scripted host: which step runs, in what
//! order, and whether the fence is lifted on every way out.

use std::collections::VecDeque;
use std::sync::Mutex;

use super::*;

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

fn ok(stdout: &str) -> Result<ScriptOutput, String> {
    Ok(ScriptOutput {
        exit_code: 0,
        stdout: stdout.to_string(),
        stderr: String::new(),
    })
}

/// A host whose answers are queued; the last answer of a queue repeats.
struct Scripted {
    monitor: Mutex<VecDeque<Result<Vec<MonitorNode>, String>>>,
    fence: Mutex<VecDeque<Result<ScriptOutput, String>>>,
    catch_up: Mutex<VecDeque<Result<ScriptOutput, String>>>,
    unfence: Mutex<VecDeque<Result<ScriptOutput, String>>>,
    promotion: Mutex<VecDeque<Result<bool, String>>>,
    calls: Mutex<Vec<String>>,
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
            promotion: Mutex::new([Ok(true)].into()),
            calls: Mutex::new(Vec::new()),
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
    async fn monitor_nodes(&self) -> Result<Vec<MonitorNode>, String> {
        self.record("monitor".to_string());
        next(&self.monitor)
    }

    async fn run_in_member(&self, nodename: &str, script: &str) -> Result<ScriptOutput, String> {
        let (kind, queue) = if script == FENCE_SCRIPT {
            ("fence", &self.fence)
        } else if script == UNFENCE_SCRIPT {
            ("unfence", &self.unfence)
        } else if script.contains("pg_stat_replication") {
            ("catch-up", &self.catch_up)
        } else {
            panic!("unexpected script: {script}")
        };
        self.record(format!("{kind}:{nodename}"));
        next(queue)
    }

    async fn perform_promotion(&self, formation: &str, nodename: &str) -> Result<bool, String> {
        self.record(format!("promote:{formation}/{nodename}"));
        next(&self.promotion)
    }
}

fn fast() -> SwitchoverTimings {
    SwitchoverTimings {
        step: Duration::from_secs(1),
        catch_up: Duration::from_millis(50),
        poll: Duration::from_millis(1),
        promotion: Duration::from_millis(50),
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
            "fence:pg-1",
            "monitor",
            "catch-up:pg-1",
            "promote:default/pg-2"
        ]
    );
    assert_eq!(started.primary, "pg-1");
    assert_eq!(started.target, "pg-2");
    assert_eq!(started.fence_lsn, 0x3000_0100);
    assert_eq!(started.sessions_ended, 2);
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
    *host.monitor.lock().unwrap() = [Ok(protected()), Err("monitor down".to_string())].into();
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
    assert_eq!(host.calls(), ["monitor", "fence:pg-1", "monitor"]);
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
        ["monitor", "fence:pg-1", "monitor", "unfence:pg-1"]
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
    let host = Scripted::new(vec![protected(), protected(), promoting()]);
    *host.promotion.lock().unwrap() = [Err("connection reset".to_string())].into();
    start(&host).await.expect("the monitor took it");
    assert!(
        !host.calls().iter().any(|c| c.starts_with("unfence")),
        "{:?}",
        host.calls()
    );
}

#[tokio::test]
async fn a_lost_promotion_answer_keeps_the_fence_while_the_monitor_cannot_be_read() {
    let host = Scripted::new(vec![protected()]);
    *host.monitor.lock().unwrap() = [
        Ok(protected()),
        Ok(protected()),
        Err("monitor connection refused".to_string()),
        Ok(promoted()),
    ]
    .into();
    *host.promotion.lock().unwrap() = [Err("connection reset".to_string())].into();
    let started = start(&host)
        .await
        .expect("the outcome is unknown, not refused");
    assert!(
        !host.calls().iter().any(|c| c.starts_with("unfence")),
        "{:?}",
        host.calls()
    );
    let why = started.unconfirmed.clone().expect("marked unconfirmed");
    assert!(
        why.contains("connection reset") && why.contains("monitor connection refused"),
        "{why}"
    );

    // Supervision then reads the monitor: here the promotion went ahead.
    assert_eq!(
        supervise_promotion(&host, &started, &fast()).await,
        PromotionEnd::Completed
    );
    assert!(!host.calls().iter().any(|c| c.starts_with("unfence")));
}

#[tokio::test]
async fn an_unconfirmed_promotion_is_unfenced_only_once_the_monitor_shows_it_abandoned() {
    let host = Scripted::new(vec![protected()]);
    *host.monitor.lock().unwrap() = [
        Ok(protected()),
        Ok(protected()),
        Err("monitor connection refused".to_string()),
        Err("monitor connection refused".to_string()),
        Ok(protected()),
    ]
    .into();
    *host.promotion.lock().unwrap() = [Err("connection reset".to_string())].into();
    let started = start(&host)
        .await
        .expect("the outcome is unknown, not refused");
    let end = supervise_promotion(&host, &started, &fast()).await;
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

#[tokio::test]
async fn a_refused_promotion_is_lifted() {
    let host = Scripted::new(vec![protected()]);
    *host.promotion.lock().unwrap() = [Err(
        "cannot fail over: primary node is not in a stable state".to_string(),
    )]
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
    *host.unfence.lock().unwrap() = [Err("agent unreachable".to_string())].into();
    let error = start(&host).await.expect_err("failed");
    let SwitchoverError::Failed { primary_after, .. } = error else {
        panic!("expected a failure");
    };
    assert_eq!(
        primary_after,
        PrimaryAfterFailure::StillReadOnly {
            reason: "agent unreachable".to_string()
        }
    );
    assert!(primary_after.describe("pg-1").contains("READ-ONLY"));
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
