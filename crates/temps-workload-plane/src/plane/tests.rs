// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use crate::testing::{
    apply_request, deployment_spec, job_spec, job_spec_with, plane_with, test_db,
};

/// One enforcing worker with exactly 512 MB of headroom. Reading it
/// takes a moment, as a database read does, so two placements started
/// together both read the facts before either decides.
struct OneSlot;

#[async_trait]
impl NodeInventory for OneSlot {
    async fn nodes(&self, _: Option<&str>) -> Result<Vec<scheduler::NodeFacts>, String> {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let mut node = scheduler::NodeFacts::control_plane(Some("linux/amd64".into()));
        node.id = 9;
        node.name = "worker-9".into();
        node.resource_policy = temps_entities::node_resource_settings::NodeResourcePolicy::Enforced;
        node.system_reserved = temps_entities::node_resource_settings::SystemReserved::NONE;
        node.usage = Some(scheduler::NodeUsage {
            cpu_percent: Some(0.0),
            memory_used_bytes: Some(0.0),
            memory_total_bytes: Some(512.0 * 1024.0 * 1024.0),
            cpu_cores: Some(4.0),
        });
        Ok(vec![node])
    }

    fn socket_gate(&self, _: Option<&str>) -> Option<scheduler::SocketGate> {
        None
    }

    async fn explain_context(
        &self,
        _: &PlacementHints,
        _: Option<&str>,
    ) -> Result<scheduler::ExplainContext, String> {
        Ok(Default::default())
    }
}

/// ADR-055 §5: two placements racing for the last 512 MB of a node:
/// exactly one is admitted, the other sees the first's reservation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_placements_cannot_both_take_the_last_slot() {
    let plane = Arc::new(
        WorkloadPlane::new(
            Arc::new(DatabaseConnection::Disconnected),
            NodeDriver(None),
            Arc::new(crate::NoEnvSource),
            Arc::new(crate::testing::RecordingAudit::default()),
            PlaneConfig::new("t-slot"),
        )
        .with_inventory(Arc::new(OneSlot)),
    );
    let mut spec = deployment_spec("app:1");
    spec.resources.requests = Some(temps_workload::ResourceAmounts {
        cpu_millis: Some(100),
        memory_mb: Some(512),
        ..Default::default()
    });
    let hints = PlacementHints {
        exclude_control_plane: true,
        ..Default::default()
    };
    let race = |name: &'static str| {
        let plane = plane.clone();
        let spec = spec.clone();
        let hints = hints.clone();
        tokio::spawn(async move { plane.schedule(name, &spec, &hints).await })
    };
    let (first, second) = (race("replica-a"), race("replica-b"));
    let outcomes = [first.await.expect("joined"), second.await.expect("joined")];
    let admitted: Vec<_> = outcomes.iter().filter_map(|o| o.as_ref().ok()).collect();
    assert_eq!(
        admitted.len(),
        1,
        "exactly one placement fits: {outcomes:?}"
    );
    assert_eq!(admitted[0].0.nodes, vec![9]);
    assert!(
        outcomes
            .iter()
            .any(|o| matches!(o, Err(PlaneError::Unschedulable { .. }))),
        "the other is refused for capacity: {outcomes:?}"
    );
    // The held reservation is what refused it: once released, the
    // slot is free again.
    drop(outcomes);
    assert!(plane.in_flight.by_node().is_empty());
    assert!(plane.schedule("replica-c", &spec, &hints).await.is_ok());
}

#[tokio::test]
async fn an_abandoned_handoff_retires_its_workload_and_a_disarmed_one_keeps_it() {
    let Some(db) = test_db().await else { return };
    let (plane, driver, _audit) = plane_with(&db);
    let abandoned = plane
        .apply(apply_request(31, "replica-a", deployment_spec("app:1")))
        .await
        .expect("applied");
    let kept = plane
        .apply(apply_request(32, "replica-b", deployment_spec("app:1")))
        .await
        .expect("applied");
    plane.reconcile_at(Utc::now(), false).await;
    assert_eq!(driver.running().len(), 2);
    let abandoned_instance = driver
        .running()
        .into_iter()
        .find(|name| name.ends_with(&format!("-{abandoned}-a1")))
        .expect("the abandoned replica's instance");

    // The caller gave up (its wait failed or it was cancelled).
    drop(plane.retire_on_drop(abandoned, "HandoffFailed", "the wait timed out"));
    plane
        .retire_on_drop(kept, "HandoffFailed", "unused")
        .disarm();
    let mut deleted = false;
    for _ in 0..100 {
        if plane
            .get(abandoned)
            .await
            .map_or(true, |view| view.deleted_at.is_some())
        {
            deleted = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(deleted, "the abandoned workload is deleted");
    plane.reconcile_at(Utc::now(), false).await;
    assert!(
        !driver.exists(&abandoned_instance),
        "and its container removed"
    );
    let view = plane.get(kept).await.expect("the disarmed workload stays");
    assert!(view.deleted_at.is_none());
    assert_eq!(driver.running().len(), 1);
}

/// A finished job stays listed for its owner until its time-to-live,
/// with the phase it ended in; `list_active` drops it at once. Another
/// owner's workloads are never listed.
#[tokio::test]
async fn an_owners_finished_job_is_listed_until_it_is_removed() {
    let Some(db) = test_db().await else { return };
    let (plane, driver, _audit) = plane_with(&db);
    let finished = plane
        .apply(apply_request(41, "restore-a", job_spec("app:1")))
        .await
        .expect("applied");
    let live = plane
        .apply(apply_request(41, "restore-b", job_spec("app:1")))
        .await
        .expect("applied");
    plane
        .apply(apply_request(42, "restore-c", job_spec("app:1")))
        .await
        .expect("applied");
    plane.reconcile_at(Utc::now(), false).await;
    let instance = driver
        .running()
        .into_iter()
        .find(|name| name.ends_with(&format!("-{finished}-a1")))
        .expect("the finished job's instance");
    driver.exit(&instance, 0);
    plane.reconcile_at(Utc::now(), false).await;

    let owner = apply_request(41, "unused", job_spec("app:1")).owner;
    let owned = plane.list_owned(&owner).await.expect("listed");
    let ids: Vec<i64> = owned.iter().map(|view| view.id).collect();
    assert_eq!(ids, vec![finished, live]);
    assert_eq!(owned[0].status.phase, WorkloadPhase::Succeeded);
    // Each view is the one `get` returns, latest instance included,
    // read in two queries rather than one per workload.
    for view in &owned {
        let one = plane.get(view.id).await.expect("read");
        assert_eq!(view.status, one.status, "workload {}", view.id);
        assert_eq!(view.attempt, one.attempt, "workload {}", view.id);
        assert_eq!(view.finished_at, one.finished_at, "workload {}", view.id);
    }
    assert_eq!(owned[0].status.exit_code, Some(0));
    assert_eq!(owned[0].attempt, 1);
    assert!(owned[0].finished_at.is_some());
    let active: Vec<i64> = plane
        .list_active(&owner)
        .await
        .expect("listed")
        .iter()
        .map(|view| view.id)
        .collect();
    assert_eq!(active, vec![live]);
}

#[tokio::test]
async fn applying_the_same_spec_twice_is_one_workload() {
    let Some(db) = test_db().await else { return };
    let (plane, _driver, _audit) = plane_with(&db);
    let first = plane
        .apply(apply_request(1, "run-a", job_spec("app:1")))
        .await
        .expect("applied");
    let again = plane
        .apply(apply_request(1, "run-a", job_spec("app:1")))
        .await
        .expect("applied");
    assert_eq!(first, again);
    let view = plane.get(first).await.expect("read");
    assert_eq!(view.generation, 1);

    let third = plane
        .apply(apply_request(1, "run-a", job_spec("app:2")))
        .await
        .expect("applied");
    assert_eq!(third, first);
    let view = plane.get(first).await.expect("read");
    assert_eq!(view.generation, 2);
    assert!(view.change_seq > 0);
}

#[tokio::test]
async fn a_refusal_is_typed_and_audit_logged() {
    let Some(db) = test_db().await else { return };
    let (plane, _driver, audit) = plane_with(&db);
    let mut spec = job_spec("app:1");
    spec.security = Some(temps_workload::SecurityProfile::HostPrivileged);
    let error = plane
        .apply(apply_request(2, "run-b", spec))
        .await
        .expect_err("refused");
    let PlaneError::Admission(refusal) = error else {
        panic!("expected an admission error, got {error}");
    };
    assert_eq!(refusal.rule, crate::AdmissionRule::SecurityProfile);
    assert_eq!(refusal.workload, "run-b");
    let logged = audit.operations();
    assert_eq!(logged.len(), 1);
    assert!(
        logged[0].starts_with("WORKLOAD_ADMISSION_REFUSED"),
        "{}",
        logged[0]
    );
    assert!(logged[0].contains("security_profile"), "{}", logged[0]);
}

/// What `apply_in` and `delete_in` write belongs to the caller's
/// transaction: rolled back, none of it is there; committed, all of it.
#[tokio::test]
async fn what_is_applied_and_deleted_in_a_transaction_stands_or_falls_with_it() {
    use sea_orm::TransactionTrait;
    let Some(db) = test_db().await else { return };
    let (plane, _driver, _audit) = plane_with(&db);
    let owner = Owner::new("cron", 71);
    let active = |plane: Arc<WorkloadPlane>, owner: Owner| async move {
        plane
            .list_active(&owner)
            .await
            .expect("active")
            .into_iter()
            .map(|run| run.name)
            .collect::<Vec<_>>()
    };
    let earlier = plane
        .apply(apply_request(71, "run-a", job_spec("app:1")))
        .await
        .expect("applied");

    let txn = db.db.begin().await.expect("a transaction");
    plane
        .delete_in(&txn, earlier, "Replaced", "stopped for the next run")
        .await
        .expect("deleted");
    plane
        .apply_in(&txn, apply_request(71, "run-b", job_spec("app:1")))
        .await
        .expect("applied");
    let inside: Vec<String> = plane
        .list_active_in(&txn, &owner)
        .await
        .expect("active")
        .into_iter()
        .map(|run| run.name)
        .collect();
    assert_eq!(inside, ["run-b"], "the transaction reads what it wrote");
    assert_eq!(
        active(plane.clone(), owner.clone()).await,
        ["run-a"],
        "nothing is visible before the commit"
    );
    txn.rollback().await.expect("rolled back");
    assert_eq!(active(plane.clone(), owner.clone()).await, ["run-a"]);

    let txn = db.db.begin().await.expect("a transaction");
    plane
        .delete_in(&txn, earlier, "Replaced", "stopped for the next run")
        .await
        .expect("deleted");
    plane
        .apply_in(&txn, apply_request(71, "run-b", job_spec("app:1")))
        .await
        .expect("applied");
    txn.commit().await.expect("committed");
    plane.committed();
    assert_eq!(active(plane.clone(), owner).await, ["run-b"]);
}

/// A workload is created when it is stored, not when the transaction it
/// is stored in began: its timeout runs from its creation, and a caller
/// may have waited in that transaction before storing it.
#[tokio::test]
async fn a_workload_stored_late_in_a_transaction_is_created_when_it_is_stored() {
    use sea_orm::TransactionTrait;
    let Some(db) = test_db().await else { return };
    let (plane, _driver, _audit) = plane_with(&db);

    let txn = db.db.begin().await.expect("a transaction");
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    let stored = plane
        .apply_in(&txn, apply_request(72, "run-a", job_spec("app:1")))
        .await
        .expect("applied");
    let row = txn
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT created_at - now() >= interval '300 milliseconds' AS when_stored \
             FROM workloads WHERE id = $1",
            [stored.into()],
        ))
        .await
        .expect("query")
        .expect("the workload");
    assert!(
        row.try_get::<bool>("", "when_stored").expect("a boolean"),
        "created at the transaction's start, before the wait"
    );
    txn.rollback().await.expect("rolled back");
}

/// A write that fails after the workload's row was written is returned
/// to the caller, with what failed and for which workload: the caller
/// rolls its transaction back, and nothing of the operation stands.
#[tokio::test]
async fn a_failure_after_the_row_is_written_is_returned_and_rolled_back_by_the_caller() {
    use sea_orm::TransactionTrait;
    let Some(db) = test_db().await else { return };
    let (plane, _driver, _audit) = plane_with(&db);
    let owner = Owner::new("cron", 73);
    let earlier = plane
        .apply(apply_request(73, "run-a", job_spec("app:1")))
        .await
        .expect("applied");
    let owned = |plane: Arc<WorkloadPlane>, owner: Owner| async move {
        plane
            .list_owned(&owner)
            .await
            .expect("owned")
            .into_iter()
            .map(|run| (run.name, run.status.phase))
            .collect::<Vec<_>>()
    };
    let before = owned(plane.clone(), owner.clone()).await;

    // The events of a workload are written after its row.
    let txn = db.db.begin().await.expect("a transaction");
    txn.execute_unprepared("ALTER TABLE workload_events RENAME TO workload_events_away")
        .await
        .expect("hidden");
    let error = plane
        .delete_in(&txn, earlier, "Replaced", "stopped for the next run")
        .await
        .expect_err("the event cannot be written");
    assert!(
        matches!(
            &error,
            PlaneError::Database { operation: "counting a repeated event", workload, .. }
                if *workload == earlier.to_string()
        ),
        "{error:?}"
    );
    txn.rollback().await.expect("rolled back");
    assert_eq!(owned(plane.clone(), owner.clone()).await, before);

    let txn = db.db.begin().await.expect("a transaction");
    txn.execute_unprepared("ALTER TABLE workload_events RENAME TO workload_events_away")
        .await
        .expect("hidden");
    let error = plane
        .apply_in(&txn, apply_request(73, "run-b", job_spec("app:1")))
        .await
        .expect_err("the event cannot be written");
    assert!(
        matches!(
            &error,
            PlaneError::Database {
                operation: "counting a repeated event",
                ..
            }
        ),
        "{error:?}"
    );
    txn.rollback().await.expect("rolled back");
    assert_eq!(owned(plane.clone(), owner).await, before);
}

/// `delete_in` stops a workload that has not finished. One that
/// finished since the caller read it, or that is gone, is nothing to
/// stop: it says so and writes nothing, so a finished job keeps its
/// time to live. `delete` of a workload that does not exist is an
/// error that names it.
#[tokio::test]
async fn deleting_in_a_transaction_leaves_a_finished_or_vanished_workload_alone() {
    use sea_orm::TransactionTrait;
    let Some(db) = test_db().await else { return };
    let (plane, driver, _audit) = plane_with(&db);
    let finished = plane
        .apply(apply_request(74, "run-a", job_spec("app:1")))
        .await
        .expect("applied");
    plane.reconcile_at(Utc::now(), false).await;
    let instance = driver
        .running()
        .into_iter()
        .find(|name| name.ends_with(&format!("-{finished}-a1")))
        .expect("the job's instance");
    driver.exit(&instance, 0);
    plane.reconcile_at(Utc::now(), false).await;
    let no_such = finished + 1_000;

    let txn = db.db.begin().await.expect("a transaction");
    for workload in [finished, no_such] {
        let stopped = plane
            .delete_in(&txn, workload, "Replaced", "stopped for the next run")
            .await
            .expect("nothing to stop");
        assert!(!stopped, "workload {workload}");
    }
    txn.commit().await.expect("committed");

    let kept = plane
        .list_owned(&Owner::new("cron", 74))
        .await
        .expect("owned");
    let [kept] = kept.as_slice() else {
        panic!("the finished job is still listed: {kept:?}");
    };
    assert_eq!(kept.status.phase, WorkloadPhase::Succeeded);
    assert_eq!(kept.deleted_at, None, "{kept:?}");
    let error = plane
        .delete(no_such, "Test", "it does not exist")
        .await
        .expect_err("no such workload");
    assert!(
        matches!(error, PlaneError::NotFound { workload_id } if workload_id == no_such),
        "{error:?}"
    );
}

/// A refusal inside a caller's transaction writes nothing outside it,
/// the audit log included: the caller reports it once the transaction
/// has ended.
#[tokio::test]
async fn a_refusal_in_a_transaction_is_audit_logged_when_the_caller_reports_it() {
    use sea_orm::TransactionTrait;
    let Some(db) = test_db().await else { return };
    let (plane, _driver, audit) = plane_with(&db);
    let mut spec = job_spec("app:1");
    spec.security = Some(temps_workload::SecurityProfile::HostPrivileged);

    let txn = db.db.begin().await.expect("a transaction");
    let error = plane
        .apply_in(&txn, apply_request(2, "run-b", spec))
        .await
        .expect_err("refused");
    assert!(matches!(error, PlaneError::Admission(_)), "{error}");
    assert!(
        audit.operations().is_empty(),
        "nothing leaves the transaction: {:?}",
        audit.operations()
    );
    txn.rollback().await.expect("rolled back");

    plane.audit_refusal(&error).await;
    let logged = audit.operations();
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert!(
        logged[0].starts_with("WORKLOAD_ADMISSION_REFUSED"),
        "{}",
        logged[0]
    );
}

#[tokio::test]
async fn the_quota_counts_the_owners_unfinished_workloads() {
    let Some(db) = test_db().await else { return };
    let (plane, _driver, _audit) = plane_with(&db);
    for i in 0..5 {
        plane
            .apply(apply_request(4, &format!("run-{i}"), job_spec("app:1")))
            .await
            .expect("applied");
    }
    let error = plane
        .apply(apply_request(4, "run-5", job_spec("app:1")))
        .await
        .expect_err("over quota");
    assert!(
        matches!(&error, PlaneError::Admission(r) if r.rule == crate::AdmissionRule::Quota),
        "{error}"
    );
    // Another owner is not affected.
    plane
        .apply(apply_request(5, "run-0", job_spec("app:1")))
        .await
        .expect("applied");
}

#[tokio::test]
async fn apply_and_wait_fails_with_the_reason_of_a_finished_run() {
    let Some(db) = test_db().await else { return };
    let (plane, driver, _audit) = plane_with(&db);
    driver.fail_prepare(true);
    let id = plane
        .apply(apply_request(3, "run-c", job_spec("app:1")))
        .await
        .expect("applied");
    plane.reconcile_at(Utc::now(), false).await;
    let error = plane
        .wait_for(id, ConditionKind::Ready, Duration::from_millis(200))
        .await
        .expect_err("failed");
    match error {
        PlaneError::ConditionFailed {
            reason, message, ..
        } => {
            assert_eq!(reason, "ArtifactPullFailed");
            assert!(message.contains("app:1"), "{message}");
        }
        other => panic!("expected ConditionFailed, got {other}"),
    }
}

#[tokio::test]
async fn apply_and_wait_times_out_with_the_condition_reason() {
    let Some(db) = test_db().await else { return };
    let (plane, driver, _audit) = plane_with(&db);
    let id = plane
        .apply(apply_request(
            6,
            "run-d",
            job_spec_with("app:1", 600, 1, None),
        ))
        .await
        .expect("applied");
    plane.reconcile_at(Utc::now(), false).await;
    let running = driver.running();
    driver.exit(&running[0], 1);
    // Observed; the retry waits for its back-off.
    plane.reconcile_at(Utc::now(), false).await;
    let error = plane
        .wait_for(id, ConditionKind::Running, Duration::from_millis(150))
        .await
        .expect_err("timed out");
    let PlaneError::WaitTimedOut {
        reason,
        message,
        condition,
        workload_id,
        ..
    } = error
    else {
        panic!("expected WaitTimedOut, got {error}");
    };
    assert_eq!(workload_id, id);
    assert_eq!(condition, ConditionKind::Running);
    assert_eq!(reason, "BackOff");
    assert!(message.contains("attempt 1 exited 1"), "{message}");

    // A condition never reported says so.
    let pending = plane
        .apply(apply_request(6, "run-e", job_spec("app:1")))
        .await
        .expect("applied");
    let error = plane
        .apply_and_wait(
            apply_request(6, "run-e", job_spec("app:1")),
            ConditionKind::Completed,
            Duration::from_millis(100),
        )
        .await
        .expect_err("timed out");
    assert!(
        matches!(&error, PlaneError::WaitTimedOut { reason, workload_id, .. }
            if reason == "NotObserved" && *workload_id == pending),
        "{error}"
    );
}

/// `delete` reads the status, writes it and records the event in one
/// transaction. Its last write is held up here: until it can finish, nothing
/// of the deletion is visible, so the row is still locked against the
/// reconciler writing how the run ended.
#[tokio::test]
async fn a_delete_shows_nothing_until_all_of_it_is_written() {
    use sea_orm::TransactionTrait;
    let Some(db) = test_db().await else { return };
    let (plane, _driver, _audit) = plane_with(&db);
    let id = plane
        .apply(apply_request(72, "run-a", job_spec("app:1")))
        .await
        .expect("applied");
    let deleted_at = || async {
        workloads::Entity::find_by_id(id)
            .one(db.db.as_ref())
            .await
            .expect("query")
            .expect("workload")
            .deleted_at
    };

    let holding = db.db.begin().await.expect("a transaction");
    holding
        .execute_unprepared("LOCK TABLE workload_events IN ACCESS EXCLUSIVE MODE")
        .await
        .expect("locked");
    let deleting = {
        let plane = plane.clone();
        tokio::spawn(async move { plane.delete(id, "Test", "deleted by the test").await })
    };
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    assert!(!deleting.is_finished(), "it waits to record its event");
    assert_eq!(deleted_at().await, None, "half a deletion is visible");

    holding.commit().await.expect("released");
    deleting.await.expect("joined").expect("deleted");
    assert!(deleted_at().await.is_some());
}
