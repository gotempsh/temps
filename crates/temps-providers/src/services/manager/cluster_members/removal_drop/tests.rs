// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Every way a member's removal can go, and what is left of its container,
//! its data volume and its row.

use super::*;
use crate::services::manager::pending_removals::drop_orphan;
use crate::services::test_support::*;
use crate::services::test_worker::{
    TestWorker, DENIED, DONE, HANGS_UP, MONITOR_ID, NO_ROUTE, OPERATION,
};
use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};
use std::collections::BTreeMap;
use std::sync::Mutex;
use temps_service_protocol::removal::GONE_CONTAINER_ID;

mod route;

const MEMBER: &str = "/agent/services/cluster-member-3";
const STOP: &str = "/agent/services/cluster-member-3/stop";
const FAILED: (&str, &str) = (
    "500 Internal Server Error",
    r#"{"success":false,"data":null,"error":"no answer from the engine"}"#,
);

/// No other service has the member's container name.
fn no_other_service() -> Vec<service_members::Model> {
    Vec::new()
}

fn failed(reason: &str) -> ExternalServiceError {
    ExternalServiceError::InternalError {
        reason: reason.to_string(),
    }
}

fn refused() -> ExternalServiceError {
    ExternalServiceError::ServiceOperationUnsupported {
        node: "worker-3".to_string(),
        operation: "drop_cluster_node",
    }
}

fn rejected() -> ExternalServiceError {
    ExternalServiceError::ServiceOperationRejected {
        node: "worker-3".to_string(),
        operation: "drop_cluster_node",
        status: 401,
        detail: "invalid token".to_string(),
    }
}

/// A member and its monitor, answering as scripted and recording what they
/// were asked.
struct Scripted {
    listing: MonitorListing,
    stops: bool,
    /// What a graceful drop, then a forced one, answers.
    graceful: Option<fn() -> ExternalServiceError>,
    forced: Option<fn() -> ExternalServiceError>,
    asked: Mutex<Vec<&'static str>>,
}

impl Scripted {
    fn listed_as(listing: MonitorListing) -> Self {
        Self {
            listing,
            stops: true,
            graceful: None,
            forced: None,
            asked: Mutex::default(),
        }
    }

    fn asked(&self) -> Vec<&'static str> {
        std::mem::take(&mut self.asked.lock().unwrap())
    }
}

impl DropSteps for Scripted {
    async fn listing(&self) -> MonitorListing {
        self.asked.lock().unwrap().push("read the monitor");
        self.listing.clone()
    }

    async fn stop_container(&self) -> Result<(), MemberStepError> {
        self.asked.lock().unwrap().push("stop");
        self.stops
            .then_some(())
            .ok_or_else(|| failed("worker did not answer").into())
    }

    async fn drop_member(&self, mode: MonitorDrop) -> Result<DroppedFromMonitor, DropFailure> {
        let (step, answer) = match mode {
            MonitorDrop::Graceful => ("drop", self.graceful),
            MonitorDrop::Force => ("force the drop", self.forced),
        };
        self.asked.lock().unwrap().push(step);
        match answer {
            Some(error) => {
                let error = error();
                Err(DropFailure {
                    may_have_run: !error.answered_without_running(),
                    error,
                })
            }
            None => Ok(DroppedFromMonitor(())),
        }
    }
}

fn unanswered() -> DropFailure {
    DropFailure::unanswered(failed("pg_autoctl drop node timed out after 20s"))
}

/// A drop that ended without an answer (a timeout, a lost connection, a
/// worker that restarted) is settled by what the monitor says next.
#[tokio::test]
async fn a_drop_without_an_answer_is_settled_by_the_monitor() {
    // It ran, and only its answer was lost: dropped.
    let steps = Scripted::listed_as(MonitorListing::Absent);
    assert!(
        confirm_failed_drop(&steps, ForcedDrop::OnceStopped, unanswered())
            .await
            .is_ok()
    );
    assert_eq!(steps.asked(), ["read the monitor"]);

    // Still a standby: stopped, with its data in place, then forced.
    let steps = Scripted::listed_as(MonitorListing::Standby { serving: true });
    assert!(
        confirm_failed_drop(&steps, ForcedDrop::OnceStopped, unanswered())
            .await
            .is_ok()
    );
    assert_eq!(
        steps.asked(),
        ["read the monitor", "stop", "force the drop"]
    );

    // On a lost node there is nothing to stop.
    let steps = Scripted::listed_as(MonitorListing::Standby { serving: false });
    assert!(
        confirm_failed_drop(&steps, ForcedDrop::NodeLost, unanswered())
            .await
            .is_ok()
    );
    assert_eq!(steps.asked(), ["read the monitor", "force the drop"]);
}

/// A silent agent is not a dead member: while the monitor vouches for a
/// member it serves, and forcing it out would leave it running unregistered.
#[tokio::test]
async fn a_member_that_serves_is_not_forced_out_because_its_agent_is_silent() {
    let steps = Scripted::listed_as(MonitorListing::Standby { serving: true });
    let failure = confirm_failed_drop(&steps, ForcedDrop::NodeLost, unanswered())
        .await
        .unwrap_err();
    assert!(
        failure
            .to_string()
            .contains("still sees the member serving"),
        "{failure}"
    );
    assert_eq!(steps.asked(), ["read the monitor"]);
}

/// The monitor's agent does not accept this server's token: every drop gets
/// that answer, so the older name is not tried, nothing is stopped and
/// nothing is forced. What the monitor already dropped is still finished.
#[tokio::test]
async fn a_drop_the_agent_rejects_ends_the_pass() {
    let mut names = Vec::new();
    let failure = drop_under_either_name("cluster-member-3", "node-3", |name| {
        names.push(name);
        async { Err(rejected()) }
    })
    .await
    .unwrap_err();
    assert_eq!(names, ["cluster-member-3"]);
    assert!(!failure.may_have_run);

    let failure = || DropFailure {
        error: rejected(),
        may_have_run: false,
    };
    for force in [ForcedDrop::OnceStopped, ForcedDrop::NodeLost] {
        let steps = Scripted::listed_as(MonitorListing::Standby { serving: false });
        let settled = confirm_failed_drop(&steps, force, failure()).await;
        assert!(settled.is_err_and(|failure| failure.error.answered_without_running()));
        assert_eq!(steps.asked(), ["read the monitor"]);
    }
    let steps = Scripted::listed_as(MonitorListing::Absent);
    assert!(
        confirm_failed_drop(&steps, ForcedDrop::OnceStopped, failure())
            .await
            .is_ok()
    );

    // The clean-up of a container whose node came back, the same way.
    let steps = Scripted {
        graceful: Some(rejected),
        ..Scripted::listed_as(MonitorListing::Standby { serving: true })
    };
    assert!(drop_orphan(&steps).await.is_err());
    assert_eq!(
        steps.asked(),
        ["read the monitor", "drop", "read the monitor"]
    );
}

/// A repeat the monitor's worker refuses still finishes a removal whose
/// drop went through before; a member the monitor lists, or may list,
/// stays, and nothing is stopped or forced.
#[tokio::test]
async fn a_refused_repeat_finishes_only_what_the_monitor_already_dropped() {
    let refusal = || DropFailure {
        error: refused(),
        may_have_run: false,
    };
    for (listing, dropped) in [
        (MonitorListing::Absent, true),
        (MonitorListing::Standby { serving: true }, false),
        (MonitorListing::Primary, false),
        (MonitorListing::Unreadable("timed out".to_string()), false),
    ] {
        let steps = Scripted::listed_as(listing.clone());
        let settled = settle_refused_drop(&steps, refusal()).await;
        assert_eq!(settled.is_ok(), dropped, "{listing:?}");
        if let Err(failure) = settled {
            assert!(failure.error.refused_service_operation(), "{listing:?}");
        }
        assert_eq!(steps.asked(), ["read the monitor"]);
    }
}

/// Everything that leaves the monitor's answer open is a failure, and none of
/// it goes further than it may: a primary, and a member of a monitor that
/// does not answer, are not even stopped.
#[tokio::test]
async fn a_member_the_monitor_may_still_list_is_not_dropped() {
    let steps = Scripted::listed_as(MonitorListing::Unreadable("connection refused".into()));
    let failure = confirm_failed_drop(&steps, ForcedDrop::OnceStopped, unanswered())
        .await
        .unwrap_err();
    assert!(failure.to_string().contains("connection refused"));
    assert!(failure.to_string().contains("timed out after 20s"));
    assert_eq!(steps.asked(), ["read the monitor"]);

    let steps = Scripted::listed_as(MonitorListing::Primary);
    let failure = confirm_failed_drop(&steps, ForcedDrop::OnceStopped, unanswered())
        .await
        .unwrap_err();
    assert!(failure.to_string().contains("trigger a failover first"));
    assert_eq!(steps.asked(), ["read the monitor"]);

    let steps = Scripted::listed_as(MonitorListing::Standby { serving: true });
    assert!(confirm_failed_drop(&steps, ForcedDrop::Never, unanswered())
        .await
        .is_err());
    assert_eq!(steps.asked(), ["read the monitor"]);

    // Its container may still run: the registration stays.
    let steps = Scripted {
        stops: false,
        ..Scripted::listed_as(MonitorListing::Standby { serving: true })
    };
    let failure = confirm_failed_drop(&steps, ForcedDrop::OnceStopped, unanswered())
        .await
        .unwrap_err();
    assert!(failure.to_string().contains("worker did not answer"));
    assert_eq!(steps.asked(), ["read the monitor", "stop"]);

    // The forced drop fails, or is refused by a policy changed meanwhile.
    for forced in [(|| failed("no answer")) as fn() -> _, refused] {
        let steps = Scripted {
            forced: Some(forced),
            ..Scripted::listed_as(MonitorListing::Standby { serving: true })
        };
        assert!(
            confirm_failed_drop(&steps, ForcedDrop::OnceStopped, unanswered())
                .await
                .is_err()
        );
        assert_eq!(
            steps.asked(),
            ["read the monitor", "stop", "force the drop"]
        );
    }
}

/// A container recorded on a lost node is back with its node, its member
/// perhaps still registered. It goes only once the monitor does not list it.
#[tokio::test]
async fn a_recorded_container_waits_for_the_monitor_too() {
    let steps = Scripted::listed_as(MonitorListing::Absent);
    assert!(drop_orphan(&steps).await.is_ok());
    assert_eq!(steps.asked(), ["read the monitor"]);

    for listing in [
        MonitorListing::Unreadable("connection refused".into()),
        MonitorListing::Primary,
    ] {
        let steps = Scripted::listed_as(listing);
        assert!(drop_orphan(&steps).await.is_err());
        assert_eq!(steps.asked(), ["read the monitor"]);
    }

    let steps = Scripted::listed_as(MonitorListing::Standby { serving: true });
    assert!(drop_orphan(&steps).await.is_ok());
    assert_eq!(steps.asked(), ["read the monitor", "drop"]);

    let steps = Scripted {
        graceful: Some(|| failed("timed out")),
        forced: Some(|| failed("timed out")),
        ..Scripted::listed_as(MonitorListing::Standby { serving: true })
    };
    assert!(drop_orphan(&steps).await.is_err());
    assert_eq!(
        steps.asked(),
        [
            "read the monitor",
            "drop",
            "read the monitor",
            "stop",
            "force the drop"
        ]
    );
}

#[test]
fn a_member_is_listed_under_either_of_its_names() {
    let names = ["cluster-member-3".to_string(), "node-3".to_string()];
    let listing = |rows, error: Option<&str>| {
        listing_in(
            &ClusterHealthReport {
                configured_standbys: 1,
                checked_at: Utc::now(),
                monitor_response_ms: 5,
                monitor_error: error.map(str::to_string),
                members: rows,
                down_members: Vec::new(),
                data_members: Vec::new(),
                primary_app_access: None,
                primary_refusal: None,
            },
            &names,
        )
    };
    let primary = cluster_member_health("cluster-member-1", "primary");
    for name in &names {
        assert_eq!(
            listing(
                vec![primary.clone(), cluster_member_health(name, "secondary")],
                None
            ),
            MonitorListing::Standby { serving: true }
        );
        assert_eq!(
            listing(vec![cluster_member_health(name, "wait_primary")], None),
            MonitorListing::Primary
        );
    }
    // Applying settings, or letting a standby join, a primary still takes
    // writes: it is no standby to drop.
    for state in [
        "single",
        "primary",
        "wait_primary",
        "join_primary",
        "apply_settings",
    ] {
        assert_eq!(
            listing(vec![cluster_member_health(&names[0], state)], None),
            MonitorListing::Primary,
            "{state}"
        );
    }
    let mut silent = cluster_member_health(&names[0], "secondary");
    silent.health = 0;
    silent.seconds_since_report = 600;
    assert_eq!(
        listing(vec![primary.clone(), silent], None),
        MonitorListing::Standby { serving: false }
    );
    assert_eq!(listing(vec![primary], None), MonitorListing::Absent);
    assert_eq!(
        listing(Vec::new(), Some("timed out")),
        MonitorListing::Unreadable("timed out".to_string())
    );
}

/// Only words about the node itself say it is not listed. A monitor
/// container without `pg_autoctl`, or whose database is missing, says "not
/// found" and "does not exist" too, with the member still registered.
#[test]
fn only_a_missing_node_reads_as_absent() {
    let node = "postgres-orders-2";
    for absent in [
        "15:02:11 812 ERROR Failed to find the node to remove on the monitor",
        "ERROR: node \"postgres-orders-2\" not found in formation \"default\"",
        "ERROR: node 'postgres-orders-2' does not exist",
    ] {
        assert!(drop_output_says_absent(node, absent), "{absent}");
    }
    for failure in [
        "exec: \"pg_autoctl\": executable file not found in $PATH",
        "sh: 1: exec: pg_autoctl: not found",
        "FATAL: database \"pg_auto_failover\" does not exist",
        "dropping \"postgres-orders-2\"\nFATAL: role \"autoctl_node\" does not exist",
        "Failed to connect to \"postgres://autoctl_node@monitor:5432/pg_auto_failover\"",
        "pg_autoctl drop node timed out",
    ] {
        assert!(!drop_output_says_absent(node, failure), "{failure}");
    }
}

/// CodeRabbit on #2306: while a monitor that answered still lists the member,
/// the removal keeps its row for a retry. A member whose data is within reach
/// is kept whether the monitor answered or not. Only a first removal of a
/// member out of reach, with the monitor down from the start, may end without
/// its answer: nothing is deleted then.
#[test]
fn a_removal_keeps_the_member_until_its_drop_is_confirmed() {
    let not_dropped = || Err(unanswered());
    let kept = MemberContainer::Kept("still there".to_string());
    let (orphaned, no_daemon) = (MemberContainer::Orphaned, MemberContainer::NoLocalDaemon);
    for (container, readable, retried) in [
        (&kept, true, false),
        (&kept, false, false),
        (&kept, false, true),
        (&orphaned, true, false),
        (&orphaned, false, true),
        (&no_daemon, true, false),
        (&no_daemon, false, false),
        (&no_daemon, false, true),
    ] {
        assert!(
            removal_not_confirmed(&not_dropped(), container, readable, retried)
                .is_some_and(|reason| reason.contains("timed out")),
            "{container:?} {readable} {retried}"
        );
    }
    assert_eq!(
        removal_not_confirmed(&not_dropped(), &orphaned, false, false),
        None
    );
    let dropped = Ok(DroppedFromMonitor(()));
    assert_eq!(removal_not_confirmed(&dropped, &kept, true, true), None);
}

/// The worker that runs both the monitor and member 8 of cluster 7.
struct Cluster {
    worker: TestWorker,
    service: external_services::Model,
    monitor: service_members::Model,
    member: service_members::Model,
}

/// What one admitted removal did.
#[derive(Debug)]
struct Ran {
    result: Result<ClusterMemberRemoval, ExternalServiceError>,
    asked: Vec<String>,
    row_deleted: bool,
    status_given_back: bool,
    /// The record of the member's container that was written.
    recorded: Option<String>,
}

impl Cluster {
    async fn on_a_worker_answering(
        answer: impl Fn(&str) -> (&'static str, &'static str) + Send + 'static,
    ) -> Self {
        let mut service = encrypted_service_model(7, serde_json::json!({}));
        service.topology = "cluster".to_string();
        let mut monitor = service_member_model(1, 0, "monitor");
        monitor.node_id = Some(3);
        let mut member = service_member_model(8, 3, "replica");
        member.node_id = Some(3);
        Self {
            worker: TestWorker::answering(answer).await,
            service,
            monitor,
            member,
        }
    }

    /// The worker's address and the authority that signed its certificate.
    fn client_reads(&self, mock: MockDatabase) -> MockDatabase {
        mock.append_query_results([vec![self.worker.node.clone()]])
            .append_query_results([vec![self.worker.settings.clone()]])
    }

    /// Carry out the removal of member 8, whose drop asks the worker `drops`
    /// times. The monitor itself cannot be read here (no server is running),
    /// so nothing but a drop's own answer can confirm it.
    async fn remove(&self, drops: usize, already_admitted: bool, readable: bool) -> Ran {
        self.remove_writing(drops, already_admitted, readable, &[Some(1); 3], &[])
            .await
    }

    /// [`Self::remove`], its writes changing that many rows, or failing. The
    /// member's status reads as each of `stored` after them, or cannot be read.
    async fn remove_writing(
        &self,
        drops: usize,
        already_admitted: bool,
        readable: bool,
        writes: &[Option<u64>],
        stored: &[Option<&str>],
    ) -> Ran {
        let admitted = (already_admitted, readable, Utc::now as fn() -> _);
        self.carry_out(drops, admitted, writes, stored).await
    }

    /// A first removal whose drop asks the worker once, of a member marked at
    /// `marked_at`; see [`Self::remove_writing`].
    async fn remove_marked_at(
        &self,
        marked_at: impl FnOnce() -> chrono::DateTime<Utc>,
        writes: &[Option<u64>],
        stored: &[Option<&str>],
    ) -> Ran {
        self.carry_out(1, (false, true, marked_at), writes, stored)
            .await
    }

    async fn carry_out(
        &self,
        drops: usize,
        (already_admitted, readable, marked_at): (
            bool,
            bool,
            impl FnOnce() -> chrono::DateTime<Utc>,
        ),
        writes: &[Option<u64>],
        stored: &[Option<&str>],
    ) -> Ran {
        let node = || vec![self.worker.node.clone()];
        let mut mock = MockDatabase::new(DatabaseBackend::Postgres);
        for _ in 0..drops {
            mock = mock
                .append_query_results([vec![self.monitor.clone(), self.member.clone()]])
                // Whether the monitor's node is lost.
                .append_query_results([node()]);
            mock = self.client_reads(mock);
        }
        for status in stored {
            mock = match status {
                Some(status) => mock.append_query_results([vec![BTreeMap::from([(
                    "status",
                    sea_orm::Value::from(*status),
                )])]]),
                None => mock.append_query_errors([sea_orm::DbErr::Custom("reset".to_string())]),
            };
        }
        // Whether the member's own node is lost, and whether another service
        // has its container name.
        mock = self.client_reads(
            mock.append_query_results([node()])
                .append_query_results([no_other_service()]),
        );
        // What a record written of its container reads as.
        mock = mock.append_query_results([vec![self.leftover()]]);
        for write in writes {
            mock = match write {
                Some(rows_affected) => mock.append_exec_results([MockExecResult {
                    last_insert_id: 0,
                    rows_affected: *rows_affected,
                }]),
                None => mock.append_exec_errors([sea_orm::DbErr::Custom("reset".to_string())]),
            };
        }
        let db = Arc::new(mock.into_connection());
        let manager = mock_service_manager_with_db(db.clone());
        let held = HeldRemoval {
            standing: None,
            monitor_readable: Some(readable),
            already_admitted,
            status_before: "running".to_string(),
            marked_at: marked_at(),
        };
        let result = manager
            .carry_out_removal(&self.service, &self.member, &held, false, readable)
            .await;
        drop(manager);
        let statements: Vec<String> = Arc::try_unwrap(db)
            .expect("database released")
            .into_transaction_log()
            .iter()
            .flat_map(|transaction| transaction.statements())
            .map(ToString::to_string)
            .collect();
        let did = |verb: &str| {
            statements
                .iter()
                .any(|sql| sql.starts_with(&format!("{verb} \"service_members\"")))
        };
        Ran {
            result,
            asked: self.worker.asked(),
            row_deleted: did("DELETE FROM"),
            status_given_back: did("UPDATE"),
            recorded: statements
                .iter()
                .find(|sql| sql.starts_with("INSERT INTO \"orphaned_service_containers\""))
                .cloned(),
        }
    }

    /// Move the member to a node that is gone, and return that node. The member
    /// may then go while the monitor is unreadable: nothing listens at its port,
    /// but the worker's agent answers.
    fn lose_the_members_node(&mut self) -> temps_entities::nodes::Model {
        self.worker.node.private_address = "127.0.0.1".to_string();
        self.monitor.port = Some(1);
        self.member.node_id = Some(4);
        self.member.status = "running".to_string();
        let mut gone = self.worker.node.clone();
        gone.id = 4;
        gone.status = "offline".to_string();
        gone
    }

    /// What a request to remove the member, whose node is `gone`, reads until
    /// the worker is asked to drop it from the monitor. Three more data members
    /// make up the cluster.
    fn reads_up_to_the_drop(
        &self,
        gone: &temps_entities::nodes::Model,
        mock: MockDatabase,
    ) -> MockDatabase {
        let service = || [vec![self.service.clone()]];
        let members = || {
            let mut all = vec![self.monitor.clone(), self.member.clone()];
            all.extend([9, 10, 11].map(|id| {
                let mut other = service_member_model(id, id, "replica");
                other.status = "running".to_string();
                other
            }));
            [all]
        };
        let worker = || [vec![self.worker.node.clone()]];
        let gone = || [vec![gone.clone()]];
        let mock = mock
            .append_query_results(service())
            .append_query_results([vec![self.member.clone()]])
            // The request's own read, then the one that decides.
            .append_query_results(members())
            .append_query_results(worker())
            .append_query_results(service())
            .append_query_results(members())
            .append_query_results(gone())
            .append_query_results(gone())
            .append_query_results(service())
            .append_query_results(members())
            .append_query_results(members())
            .append_query_results(worker())
            .append_query_results(service())
            .append_query_results(gone())
            .append_query_results(gone())
            // The hold, then the drop.
            .append_query_results(service())
            .append_query_results(members())
            .append_query_results(members())
            .append_query_results(worker());
        self.client_reads(mock)
    }

    /// The container a removed member of this cluster left on the worker, its
    /// cluster restored since.
    fn leftover(&self) -> orphaned_service_containers::Model {
        orphaned_service_containers::Model {
            id: 5,
            node_id: 3,
            container_name: self.member.container_name.clone(),
            container_id: None,
            service_id: None,
            attempts: 1,
            last_error: None,
            created_at: Utc::now() - chrono::Duration::hours(1),
            updated_at: Utc::now(),
        }
    }

    /// Remove [`Self::leftover`]. Also whether its record was deleted.
    async fn clean_up_a_leftover(&self) -> (Result<(), MemberStepError>, bool) {
        let mock = MockDatabase::new(DatabaseBackend::Postgres)
            // No member under the name on that node, looked up twice.
            .append_query_results([Vec::<service_members::Model>::new(), vec![]])
            .append_query_results([no_other_service()]);
        let db = Arc::new(
            self.client_reads(mock)
                .append_exec_results([MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let manager = mock_service_manager_with_db(db.clone());
        let cleaned = manager.remove_orphaned_container(&self.leftover()).await;
        drop(manager);
        let record_deleted = Arc::try_unwrap(db)
            .expect("database released")
            .into_transaction_log()
            .iter()
            .flat_map(|transaction| transaction.statements())
            .any(|statement| {
                statement
                    .sql
                    .starts_with("DELETE FROM \"orphaned_service_containers\"")
            });
        (cleaned, record_deleted)
    }
}

/// Dropped: the container and its data go next, then the row.
#[tokio::test]
async fn a_dropped_member_is_deleted() {
    let cluster = Cluster::on_a_worker_answering(|_| DONE).await;
    let ran = cluster.remove(1, false, true).await;
    assert!(ran.result.is_ok(), "{ran:?}");
    assert_eq!(ran.asked, [OPERATION, MEMBER]);
    assert!(ran.row_deleted);
    assert_eq!(ran.recorded, None, "its name is free");
}

/// A drop is sent to the monitor's container as it was found, by Docker's ID of
/// it. One that arrives only after a Retry has rebuilt the monitor under the same
/// name finds no such container, instead of dropping the new cluster's member.
#[tokio::test]
async fn a_drop_is_sent_to_the_monitors_container_by_its_id() {
    let cluster = Cluster::on_a_worker_answering(|_| DONE).await;
    cluster.remove(1, false, true).await;
    assert_eq!(
        cluster.worker.operations(),
        [("drop_cluster_node".to_string(), MONITOR_ID.to_string())]
    );
}

/// The connection is lost, the command fails, or the worker restarts and
/// answers nothing: the monitor may still list the member. Neither its
/// container nor its data is touched and it stays `removing`, whether this is
/// the first try or the background retry, and whether the monitor answered
/// when the removal was admitted.
#[tokio::test]
async fn a_member_whose_drop_got_no_answer_keeps_its_data() {
    for answer in [HANGS_UP, FAILED] {
        for (retried, readable) in [(false, true), (false, false), (true, true), (true, false)] {
            let cluster = Cluster::on_a_worker_answering(move |_| answer).await;
            let ran = cluster.remove(2, retried, readable).await;
            assert!(
                matches!(
                    &ran.result,
                    Err(ExternalServiceError::ClusterMemberRemovalIncomplete { reason, .. })
                        if reason.contains("its data was not deleted")
                ),
                "{ran:?}"
            );
            assert_eq!(ran.asked, [OPERATION, OPERATION], "asked for nothing else");
            assert!(!ran.row_deleted && !ran.status_given_back, "{ran:?}");
        }
    }
}

/// A drop that never answers is given up at its bound, the same way: asked
/// once, since the bound covers both names. The clock is paused, so it jumps to
/// that bound as soon as nothing else is left to do. The network goes by real
/// time, so only a worker that stays silent may be waited for here.
#[tokio::test(start_paused = true)]
async fn a_member_whose_drop_never_answers_keeps_its_data() {
    let never = |_| std::future::pending::<Result<MonitorDropOutcome, ExternalServiceError>>();
    assert!(tokio::time::timeout(
        MEMBER_GRACEFUL_DROP_TIMEOUT,
        drop_under_either_name("cluster-member-3", "node-3", never),
    )
    .await
    .is_err());

    let mut cluster = Cluster::on_a_worker_answering(|_| DONE).await;
    // Takes the connection and never answers it.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    cluster.worker.node.address = format!("https://{}", silent.local_addr().unwrap());
    let ran = cluster.remove(1, false, true).await;
    assert!(
        matches!(
            &ran.result,
            Err(ExternalServiceError::ClusterMemberRemovalIncomplete { reason, .. })
                if reason.contains("timed out after 20s")
                    && reason.contains("its data was not deleted")
        ),
        "{ran:?}"
    );
    assert!(!ran.row_deleted && !ran.status_given_back, "{ran:?}");
}

/// The worker is gone altogether, nothing listens at its address: asked under
/// both names, and the member keeps its data.
#[tokio::test]
async fn a_member_whose_worker_is_gone_keeps_its_data() {
    let mut cluster = Cluster::on_a_worker_answering(|_| DONE).await;
    cluster.worker.node.address = "https://127.0.0.1:1".to_string();
    let ran = cluster.remove(2, false, true).await;
    assert!(
        matches!(
            &ran.result,
            Err(ExternalServiceError::ClusterMemberRemovalIncomplete { reason, .. })
                if reason.contains("Failed to reach agent")
                    && reason.contains("its data was not deleted")
        ),
        "{ran:?}"
    );
    assert!(!ran.row_deleted && ran.asked.is_empty(), "{ran:?}");
}

/// The console's request ends while the monitor's worker is being asked, and
/// that worker then refuses. The removal still goes to its end: the member gets
/// its status back, and nothing deletes it later.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_removal_is_taken_back_after_its_caller_left() {
    let (asked, mut arrived) = tokio::sync::mpsc::channel(1);
    let (answer_now, answer) = std::sync::mpsc::channel::<()>();
    let mut cluster = Cluster::on_a_worker_answering(move |_| {
        asked.try_send(()).unwrap();
        answer.recv().unwrap();
        NO_ROUTE
    })
    .await;
    let gone = cluster.lose_the_members_node();
    let written = MockExecResult {
        last_insert_id: 0,
        rows_affected: 1,
    };
    let db = Arc::new(
        cluster
            .reads_up_to_the_drop(&gone, MockDatabase::new(DatabaseBackend::Postgres))
            .append_exec_results([written.clone(), written])
            .into_connection(),
    );
    let manager = mock_service_manager_with_db(db.clone());

    {
        let mut request = Box::pin(manager.remove_cluster_member(7, 8));
        tokio::select! {
            ended = &mut request => panic!("the worker was never asked: {ended:?}"),
            asked = arrived.recv() => asked.expect("the worker is asked"),
        }
        // The client disconnects.
    }
    drop(manager);
    answer_now.send(()).unwrap();

    // The removal holds the database until it has ended.
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while Arc::strong_count(&db) > 1 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the removal ends");
    let updates: Vec<String> = Arc::try_unwrap(db)
        .expect("database released")
        .into_transaction_log()
        .iter()
        .flat_map(|transaction| transaction.statements())
        .filter(|statement| statement.sql.starts_with("UPDATE \"service_members\""))
        .map(ToString::to_string)
        .collect();
    let [marked, given_back] = updates.as_slice() else {
        panic!("marked, then given back: {updates:?}");
    };
    assert!(marked.contains(r#"SET "status" = 'removing'"#), "{marked}");
    assert!(
        given_back.contains(r#"SET "status" = 'running'"#),
        "{given_back}"
    );
}

/// On a real database: a health check clears an old drop record of the member,
/// moving its row's time, between the removal's mark and the refusal. The member
/// still gets its status back, so the background pass never finds it.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn a_refused_removal_is_taken_back_after_a_health_check_touched_the_row() {
    let (manager, _test_db) = setup_test_manager_or_skip!();
    let service_id = insert_cluster_at_auth_version(
        &manager,
        "rm-refused",
        None,
        &[
            ("monitor", "running"),
            ("replica", "running"),
            ("replica", "running"),
        ],
    )
    .await;
    let db = manager.db.as_ref();
    let read = || async {
        service_members::Entity::find()
            .filter(service_members::Column::ServiceId.eq(service_id))
            .filter(service_members::Column::Ordinal.eq(1))
            .one(db)
            .await
            .unwrap()
            .unwrap()
    };
    let member = read().await;
    let quorum = RemovalQuorum {
        lost_replacement: None,
        member_out_of_quorum: true,
        not_protecting: HashSet::new(),
        protecting: None,
        vouched: HashSet::new(),
    };
    let held = manager
        .hold_member_for_removal(service_id, &member, &quorum)
        .await
        .unwrap();
    assert_eq!(read().await.status, MEMBER_REMOVING_STATUS);

    // As `clear_contradicted_drop_marks` writes it.
    service_members::Entity::update_many()
        .col_expr(
            service_members::Column::MonitorDroppedAt,
            Expr::value(Option::<chrono::DateTime<Utc>>::None),
        )
        .col_expr(
            service_members::Column::UpdatedAt,
            Expr::value(held.marked_at + chrono::Duration::seconds(3)),
        )
        .filter(service_members::Column::Id.eq(member.id))
        .exec(db)
        .await
        .unwrap();

    manager
        .release_refused_removal(&member, &held, &refused())
        .await
        .unwrap();
    assert_eq!(read().await.status, "running");
}

/// Refused outright: nothing changed, so the member is given its status back,
/// unless an earlier request had begun removing it.
#[tokio::test]
async fn a_refused_removal_deletes_nothing() {
    for answer in [NO_ROUTE, DENIED] {
        for retried in [false, true] {
            let cluster = Cluster::on_a_worker_answering(move |_| answer).await;
            let ran = cluster.remove(1, retried, true).await;
            assert!(ran
                .result
                .as_ref()
                .is_err_and(ExternalServiceError::refused_service_operation));
            assert_eq!(ran.asked, [OPERATION]);
            assert!(!ran.row_deleted);
            assert_eq!(ran.status_given_back, !retried);
        }
    }
}

/// The refusal is all that happened, but the member could not be given its
/// status back. It is still marked for removal, and later removed without
/// anyone asking again: the answer says so, and does not read as "nothing
/// happened". A write that fails once is made again. One that went through
/// and lost its answer leaves nothing for the next try to change: the stored
/// status tells that apart from a newer removal, which is left as it is.
#[tokio::test]
async fn a_refused_removal_that_cannot_be_taken_back_says_so() {
    for (writes, stored, taken_back) in [
        (&[None, Some(1)][..], &[][..], true),
        (&[None, Some(0)][..], &[Some("running")][..], true),
        (&[None, None, None][..], &[Some("running")][..], true),
        (
            &[None, None, None][..],
            &[None, Some("removing")][..],
            false,
        ),
        (&[None, None, None][..], &[None, None, None][..], false),
        (&[Some(0)][..], &[Some("removing")][..], false),
    ] {
        let cluster = Cluster::on_a_worker_answering(|_| NO_ROUTE).await;
        let ran = cluster.remove_writing(1, false, true, writes, stored).await;
        assert_eq!(ran.asked, [OPERATION]);
        assert!(!ran.row_deleted);
        match ran.result.unwrap_err() {
            ExternalServiceError::ServiceOperationUnsupported { .. } => {
                assert!(taken_back, "{writes:?} {stored:?}")
            }
            ExternalServiceError::ClusterMemberRemovalIncomplete { reason, .. } => {
                assert!(!taken_back, "{writes:?} {stored:?}");
                assert!(reason.contains("Update the node's agent"), "{reason}");
                // Not claimed when nothing could be read.
                let marked = match stored.last() {
                    Some(Some(_)) => "is still marked for removal",
                    _ => "may still be marked for removal",
                };
                assert!(reason.contains(marked), "{reason}");
            }
            other => panic!("{writes:?}: {other:?}"),
        }
    }
}

/// The agent does not accept this server's token: asked once, the member
/// kept as being removed for a retry, its data in place.
#[tokio::test]
async fn a_removal_whose_drop_is_rejected_asks_once_and_keeps_the_data() {
    const BAD_TOKEN: (&str, &str) = (
        "401 Unauthorized",
        r#"{"success":false,"data":null,"error":"invalid token"}"#,
    );
    let cluster = Cluster::on_a_worker_answering(|_| BAD_TOKEN).await;
    let ran = cluster.remove(1, false, true).await;
    assert!(
        matches!(
            &ran.result,
            Err(ExternalServiceError::ClusterMemberRemovalIncomplete { reason, .. })
                if reason.contains("its data was not deleted")
        ),
        "{ran:?}"
    );
    assert_eq!(ran.asked, [OPERATION]);
    assert!(!ran.row_deleted && !ran.status_given_back, "{ran:?}");
}

/// The first name's drop is lost, then the older name's is refused. The
/// monitor may have run the first one, so the member is not given back as a
/// healthy one: it stays `removing`, its data in place.
#[tokio::test]
async fn a_refusal_after_a_lost_answer_keeps_the_member_removing() {
    let asked = std::sync::atomic::AtomicUsize::new(0);
    let cluster = Cluster::on_a_worker_answering(move |_| {
        match asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
            0 => HANGS_UP,
            _ => DENIED,
        }
    })
    .await;
    let ran = cluster.remove(2, false, true).await;
    assert!(ran
        .result
        .as_ref()
        .is_err_and(ExternalServiceError::refused_service_operation));
    assert_eq!(ran.asked, [OPERATION, OPERATION]);
    assert!(!ran.row_deleted && !ran.status_given_back, "{ran:?}");
}

/// The monitor dropped the member and the worker then failed halfway through
/// deleting it: the row stays, and the retry finds the member already dropped
/// and deletes what is left.
#[tokio::test]
async fn a_failure_while_deleting_is_finished_by_the_retry() {
    for answer in [HANGS_UP, FAILED] {
        let cluster = Cluster::on_a_worker_answering(
            move |path| if path == OPERATION { DONE } else { answer },
        )
        .await;
        let ran = cluster.remove(1, false, true).await;
        assert!(
            matches!(
                &ran.result,
                Err(ExternalServiceError::ClusterMemberRemovalIncomplete { reason, .. })
                    if reason.contains("could not be removed")
            ),
            "{ran:?}"
        );
        assert_eq!(ran.asked, [OPERATION, MEMBER]);
        assert!(!ran.row_deleted && !ran.status_given_back, "{ran:?}");
    }

    const ABSENT: (&str, &str) = (
        "200 OK",
        r#"{"success":true,"data":{"exit_code":1,"stdout":"","stderr":"Failed to find the node to remove on the monitor"},"error":null}"#,
    );
    let cluster = Cluster::on_a_worker_answering(|path| match path {
        OPERATION => ABSENT,
        _ => DONE,
    })
    .await;
    let ran = cluster.remove(2, true, true).await;
    assert!(ran.result.is_ok(), "{ran:?}");
    assert_eq!(ran.asked, [OPERATION, OPERATION, MEMBER]);
    assert!(ran.row_deleted);
}

/// Stopping before a forced drop never removes anything. A container that is
/// already gone counts as stopped; one that may still run does not.
#[tokio::test]
async fn a_member_is_stopped_without_removing_it() {
    const RUNNING: (&str, &str) = (
        "200 OK",
        r#"{"success":true,"data":{"container_name":"cluster-member-3","container_id":"c3","running":true,"health":null},"error":null}"#,
    );
    const MISSING: (&str, &str) = (
        "200 OK",
        r#"{"success":true,"data":{"container_name":"cluster-member-3","container_id":null,"running":false,"health":null},"error":null}"#,
    );
    const STOPPED: (&str, &str) = (
        "200 OK",
        r#"{"success":true,"data":"stopped","error":null}"#,
    );
    for (stop, status, stopped) in [
        (STOPPED, RUNNING, true),
        (FAILED, MISSING, true),
        (FAILED, RUNNING, false),
        (FAILED, FAILED, false),
        (HANGS_UP, HANGS_UP, false),
    ] {
        let cluster =
            Cluster::on_a_worker_answering(
                move |path| {
                    if path.starts_with(STOP) {
                        stop
                    } else {
                        status
                    }
                },
            )
            .await;
        let mut mock =
            MockDatabase::new(DatabaseBackend::Postgres).append_query_results([no_other_service()]);
        for _ in 0..2 {
            mock = cluster.client_reads(mock);
        }
        let manager = mock_service_manager_with_db(Arc::new(mock.into_connection()));
        let steps = MemberDrop::of_member(&manager, &cluster.service, &cluster.member);
        assert_eq!(steps.stop_container().await.is_ok(), stopped);
        let asked = cluster.worker.asked();
        assert!(asked[0].starts_with(STOP), "{asked:?}");
        assert!(asked[1..]
            .iter()
            .all(|path| path == &format!("{MEMBER}/status")));
    }
}

/// A second removal of a member while the first still runs is turned away
/// before it does anything.
#[tokio::test]
async fn overlapping_removals_of_a_member_never_both_act() {
    let mut service = encrypted_service_model(7, serde_json::json!({}));
    service.topology = "cluster".to_string();
    let member = service_member_model(8, 3, "replica");
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![service.clone()]])
            .append_query_results([vec![member]])
            .into_connection(),
    );
    let manager = mock_service_manager_with_db(db.clone());
    let _running =
        MemberRemovalClaim::try_new(&manager.cluster_work, 7, RemovalOf::Member(8)).unwrap();
    let error = manager.remove_cluster_member(7, 8).await.unwrap_err();
    assert!(
        matches!(
            &error,
            ExternalServiceError::ClusterMemberRemovalIncomplete { member_id: 8, reason, .. }
                if reason == "another request is already removing it"
        ),
        "{error:?}"
    );
    drop(manager);
    let log = Arc::try_unwrap(db)
        .expect("database released")
        .into_transaction_log();
    assert_eq!(log.len(), 2, "only the service and member lookups ran");
}

/// A removal that read the member before another one finished it stops at the
/// hold: the container name may already belong to a new member.
#[tokio::test]
async fn a_removal_of_a_member_already_gone_stops_at_the_hold() {
    let mut service = encrypted_service_model(7, serde_json::json!({}));
    service.topology = "cluster".to_string();
    let member = service_member_model(8, 3, "replica");
    let replacement = service_member_model(9, 3, "replica");
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![service]])
            .append_query_results([vec![replacement]])
            .into_connection(),
    );
    let manager = mock_service_manager_with_db(db);
    let quorum = RemovalQuorum {
        lost_replacement: None,
        member_out_of_quorum: true,
        not_protecting: HashSet::new(),
        protecting: None,
        vouched: HashSet::new(),
    };
    let error = manager
        .hold_member_for_removal(7, &member, &quorum)
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            ExternalServiceError::ClusterMemberNotFound {
                service_id: 7,
                member_id: 8
            }
        ),
        "{error:?}"
    );
}

/// An in-place restore marks its cluster `creating` under the row lock before it
/// deletes anything, and its new members take the old names. A removal that read
/// the cluster before stops at the hold, with nothing marked, a retry too.
#[tokio::test]
async fn a_removal_is_refused_while_its_cluster_is_rebuilt() {
    for status in ["running", MEMBER_REMOVING_STATUS] {
        let mut service = encrypted_service_model(7, serde_json::json!({}));
        service.topology = "cluster".to_string();
        service.status = "creating".to_string();
        let mut member = service_member_model(8, 3, "replica");
        member.status = status.to_string();
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![service]])
                .append_query_results([vec![member.clone()]])
                .into_connection(),
        );
        let manager = mock_service_manager_with_db(db.clone());
        let quorum = RemovalQuorum {
            lost_replacement: None,
            member_out_of_quorum: true,
            not_protecting: HashSet::new(),
            protecting: None,
            vouched: HashSet::new(),
        };
        let error = manager
            .hold_member_for_removal(7, &member, &quorum)
            .await
            .unwrap_err();
        assert!(
            matches!(
                &error,
                ExternalServiceError::ClusterNotSettled { service_id: 7, status, .. }
                    if status == "creating"
            ),
            "{error:?}"
        );
        drop(manager);
        let log = Arc::try_unwrap(db)
            .expect("database released")
            .into_transaction_log();
        assert!(
            log.iter()
                .flat_map(|transaction| transaction.statements())
                .all(|statement| !statement.sql.starts_with("UPDATE")),
            "nothing was marked: {log:?}"
        );
    }
}

/// A restore may take a cluster over once a member's mark is older than a
/// removal lasts, so a removal ends at its limit whatever it is waiting for,
/// and one already past it asks nothing of the worker.
#[tokio::test]
async fn a_removal_never_outlives_its_mark() {
    let mut cluster = Cluster::on_a_worker_answering(|_| DONE).await;
    // Takes the connection and never answers it.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    cluster.worker.node.address = format!("https://{}", silent.local_addr().unwrap());
    let with_mark_of_age = |age: chrono::Duration| {
        let mock = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![cluster.monitor.clone(), cluster.member.clone()]])
            .append_query_results([vec![cluster.worker.node.clone()]]);
        let db = Arc::new(cluster.client_reads(mock).into_connection());
        let manager = mock_service_manager_with_db(db.clone());
        let held = HeldRemoval {
            standing: None,
            monitor_readable: Some(true),
            already_admitted: false,
            status_before: "running".to_string(),
            marked_at: Utc::now() - age,
        };
        let (service, member) = (&cluster.service, &cluster.member);
        async move {
            let removed = manager
                .carry_out_removal(service, member, &held, false, true)
                .await;
            drop(manager);
            let log = Arc::try_unwrap(db)
                .expect("database released")
                .into_transaction_log();
            (removed, log.len())
        }
    };

    let just_in_time = MEMBER_REMOVAL_LIMIT - chrono::Duration::milliseconds(500);
    for (age, began) in [(just_in_time, true), (MEMBER_REMOVAL_LIMIT, false)] {
        let (removed, statements) = with_mark_of_age(age).await;
        assert!(
            matches!(
                &removed,
                Err(ExternalServiceError::ClusterMemberRemovalIncomplete {
                    member_id: 8, reason, ..
                }) if reason.contains("did not end within 240 seconds")
            ),
            "{removed:?}"
        );
        assert_eq!(
            statements > 0,
            began,
            "a removal past its limit starts nothing"
        );
    }
    assert!(MEMBER_REMOVAL_LIMIT < MEMBER_REMOVAL_SETTLED_AFTER);
}

/// With the monitor down nothing tells the primary from a standby: every data
/// member is stored as `replica`. A member whose node is reachable is refused,
/// first try or retry, before it is marked and before its worker, which would
/// still run the drop, is asked for anything.
#[tokio::test]
async fn a_reachable_member_is_not_removed_while_the_monitor_is_down() {
    let health = |monitor_error: Option<&str>| ClusterHealthReport {
        configured_standbys: 2,
        checked_at: Utc::now(),
        monitor_response_ms: 5,
        monitor_error: monitor_error.map(str::to_string),
        members: match monitor_error {
            None => vec![cluster_member_health("cluster-member-3", "primary")],
            Some(_) => Vec::new(),
        },
        down_members: Vec::new(),
        data_members: Vec::new(),
        primary_app_access: None,
        primary_refusal: None,
    };
    for status in ["running", MEMBER_REMOVING_STATUS] {
        let mut cluster = Cluster::on_a_worker_answering(|_| DONE).await;
        cluster.member.status = status.to_string();
        // The member is the real primary, which only an answer shows.
        let is_primary = |error| {
            super::super::super::lost_members::standing_of(&cluster.member, false, &health(error))
                .live_primary
        };
        assert_eq!(cluster.member.role, "replica");
        assert!(is_primary(None) && !is_primary(Some("connection refused")));

        // The worker's agent answers; nothing listens at the monitor's port.
        cluster.worker.node.private_address = "127.0.0.1".to_string();
        cluster.monitor.port = Some(1);
        let service = || [vec![cluster.service.clone()]];
        let members = || [vec![cluster.monitor.clone(), cluster.member.clone()]];
        let node = || [vec![cluster.worker.node.clone()]];
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(service())
                .append_query_results([vec![cluster.member.clone()]])
                // The request's own read: the monitor's member, node and
                // credentials, then the members, their nodes and this one's.
                .append_query_results(members())
                .append_query_results(node())
                .append_query_results(service())
                .append_query_results(members())
                .append_query_results(node())
                .append_query_results(node())
                // The read that decides, the same way.
                .append_query_results(service())
                .append_query_results(members())
                .append_query_results(members())
                .append_query_results(node())
                .append_query_results(service())
                .append_query_results(node())
                .append_query_results(node())
                .into_connection(),
        );
        let manager = mock_service_manager_with_db(db.clone());
        let error = manager.remove_cluster_member(7, 8).await.unwrap_err();
        assert!(
            matches!(
                &error,
                ExternalServiceError::ClusterMemberRemovalNeedsMonitor {
                    service_id: 7,
                    member_id: 8,
                    container_name,
                    reason,
                } if container_name == "cluster-member-3" && reason.contains("127.0.0.1:1")
            ),
            "{status}: {error:?}"
        );
        assert!(cluster.worker.asked().is_empty(), "the drop was not sent");
        drop(manager);
        let log = Arc::try_unwrap(db)
            .expect("database released")
            .into_transaction_log();
        assert!(
            log.iter()
                .flat_map(|transaction| transaction.statements())
                .all(|statement| statement.sql.starts_with("SELECT")),
            "nothing was changed: {log:?}"
        );
    }
}

/// A cluster restored while its clean-up runs takes the names of its members
/// from the start again: the member the monitor lists under the recorded name is
/// then the restored one. The name is looked up before every request, so one
/// taken after the clean-up began ends it with nothing asked of any node.
#[tokio::test]
async fn a_name_taken_during_the_clean_up_ends_it() {
    let cluster = Cluster::on_a_worker_answering(|_| DONE).await;
    let orphan = orphaned_service_containers::Model {
        id: 5,
        node_id: 3,
        container_name: cluster.member.container_name.clone(),
        container_id: None,
        service_id: Some(7),
        attempts: 0,
        last_error: None,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    let mut restored = cluster.member.clone();
    restored.id = 21;
    restored.node_id = None;
    let free = Vec::<service_members::Model>::new;
    let monitor = || vec![cluster.monitor.clone()];
    let node = || vec![cluster.worker.node.clone()];

    // The monitor's container is looked up on its worker, then the name.
    let looked_up = |mock: MockDatabase| {
        cluster.client_reads(
            mock.append_query_results([monitor()])
                .append_query_results([node()]),
        )
    };

    // Free: the drop is sent.
    let mock = looked_up(MockDatabase::new(DatabaseBackend::Postgres));
    let mock = mock.append_query_results([free()]);
    let manager = mock_service_manager_with_db(Arc::new(mock.into_connection()));
    let steps = MemberDrop::of_orphan(&manager, &cluster.service, &orphan);
    assert!(steps.drop_member(MonitorDrop::Graceful).await.is_ok());
    assert_eq!(cluster.worker.asked(), [OPERATION]);

    // Taken: neither name is dropped, forced or not, and nothing is stopped.
    let taken = || vec![restored.clone()];
    let mut mock = MockDatabase::new(DatabaseBackend::Postgres);
    for _ in 0..4 {
        mock = looked_up(mock).append_query_results([taken()]);
    }
    let mock = mock.append_query_results([taken()]);
    let manager = mock_service_manager_with_db(Arc::new(mock.into_connection()));
    let steps = MemberDrop::of_orphan(&manager, &cluster.service, &orphan);
    for mode in [MonitorDrop::Graceful, MonitorDrop::Force] {
        let failure = steps.drop_member(mode).await.unwrap_err();
        assert!(failure.to_string().contains("member 21"), "{failure}");
    }
    let reason = steps.stop_container().await.unwrap_err().to_string();
    assert!(reason.contains("holds the name"), "{reason}");
    assert_eq!(
        cluster.worker.asked(),
        [OPERATION],
        "nothing more was asked"
    );
}

/// No row holds the name of a recorded container, so the one that is stopped to
/// force its drop is named by its ID where that is known.
#[tokio::test]
async fn a_clean_up_stops_the_container_that_was_recorded() {
    for (container_id, stopped) in [
        (Some("01d0"), "/agent/services/01d0/stop"),
        (Some(""), "/agent/services/cluster-member-3/stop"),
        (None, "/agent/services/cluster-member-3/stop"),
    ] {
        let cluster = Cluster::on_a_worker_answering(|_| DONE).await;
        let orphan = orphaned_service_containers::Model {
            id: 5,
            node_id: 3,
            container_name: cluster.member.container_name.clone(),
            container_id: container_id.map(str::to_string),
            service_id: Some(7),
            attempts: 0,
            last_error: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let mock = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<service_members::Model>::new(), no_other_service()]);
        let manager =
            mock_service_manager_with_db(Arc::new(cluster.client_reads(mock).into_connection()));
        let steps = MemberDrop::of_orphan(&manager, &cluster.service, &orphan);
        steps.stop_container().await.expect("stopped");
        let asked = cluster.worker.asked();
        let paths: Vec<&str> = asked
            .iter()
            .filter_map(|asked| asked.split('?').next())
            .collect();
        assert_eq!(paths, [stopped]);
    }
}

/// A worker that failed to stop a container named by its ID may have put no stop
/// on record, so an older start could still run one that is merely not running:
/// its drop is not forced then. One that is gone cannot run again, and a stop by
/// name is on record before Docker is asked.
#[tokio::test]
async fn a_failed_stop_by_id_is_settled_only_by_a_container_that_is_gone() {
    const FAILED: (&str, &str) = (
        "500 Internal Server Error",
        r#"{"success":false,"data":null,"error":"could not look up the name"}"#,
    );
    const EXITED: (&str, &str) = (
        "200 OK",
        r#"{"success":true,"data":{"container_name":"cluster-member-3","container_id":"01d0","running":false,"health":null,"state":"exited"},"error":null}"#,
    );
    const MISSING: (&str, &str) = (
        "200 OK",
        r#"{"success":true,"data":{"container_name":"cluster-member-3","container_id":null,"running":false,"health":null},"error":null}"#,
    );
    for (container_id, observed, settled) in [
        (Some("01d0"), EXITED, false),
        (Some("01d0"), MISSING, true),
        (None, EXITED, true),
    ] {
        let cluster = Cluster::on_a_worker_answering(move |path| {
            if path.contains("/stop") {
                FAILED
            } else {
                observed
            }
        })
        .await;
        let orphan = orphaned_service_containers::Model {
            id: 5,
            node_id: 3,
            container_name: cluster.member.container_name.clone(),
            container_id: container_id.map(str::to_string),
            service_id: Some(7),
            attempts: 0,
            last_error: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let mock = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<service_members::Model>::new(), no_other_service()]);
        let mock = cluster.client_reads(cluster.client_reads(mock));
        let manager = mock_service_manager_with_db(Arc::new(mock.into_connection()));
        let stopped = MemberDrop::of_orphan(&manager, &cluster.service, &orphan)
            .stop_container()
            .await;
        assert_eq!(stopped.is_ok(), settled, "{container_id:?}: {stopped:?}");
        assert_eq!(cluster.worker.asked().len(), 2, "stopped, then observed");
    }
}

/// An in-place restore releases the containers its cluster's removed members left
/// on lost nodes: their monitor is gone, and the new one may list a restored
/// member elsewhere under the same name. The container is removed from its node,
/// and nothing is asked of a monitor.
#[tokio::test]
async fn a_restored_clusters_leftover_is_removed_without_asking_its_monitor() {
    let cluster = Cluster::on_a_worker_answering(|_| DONE).await;
    let (cleaned, record_deleted) = cluster.clean_up_a_leftover().await;
    cleaned.expect("removed");
    assert_eq!(cluster.worker.asked(), [MEMBER]);
    assert!(record_deleted, "the record is gone");
}

/// The monitor on this server is looked up before the name is, and the drop
/// goes to that container by its id: one a restore creates meanwhile under the
/// same container name has another id, and is never asked.
#[tokio::test]
async fn a_clean_up_drops_from_the_monitor_it_looked_up() {
    use axum::http::{StatusCode, Uri};
    use axum::response::IntoResponse;

    let asked = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = asked.clone();
    let docker = axum::Router::new().fallback(move |uri: Uri| async move {
        let path = uri.path();
        seen.lock()
            .unwrap()
            .push(path[path.find("/containers").unwrap_or(0)..].to_string());
        if path.ends_with("/json") {
            axum::Json(serde_json::json!({ "Id": "0ld" })).into_response()
        } else {
            // Replaced meanwhile.
            (
                StatusCode::NOT_FOUND,
                axum::Json(serde_json::json!({ "message": "No such container: 0ld" })),
            )
                .into_response()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, docker).await });

    let mut service = encrypted_service_model(7, serde_json::json!({}));
    service.topology = "cluster".to_string();
    let monitor = service_member_model(1, 0, "monitor");
    let orphan = orphaned_service_containers::Model {
        id: 5,
        node_id: 3,
        container_name: "cluster-member-3".to_string(),
        container_id: None,
        service_id: Some(7),
        attempts: 0,
        last_error: None,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    let mut mock = MockDatabase::new(DatabaseBackend::Postgres);
    for _ in ["cluster-member-3", "node-3"] {
        mock = mock.append_query_results([vec![monitor.clone()], vec![]]);
    }
    let db = Arc::new(mock.into_connection());
    let manager = ExternalServiceManager::new(
        db.clone(),
        Arc::new(temps_core::EncryptionService::new_from_password("test")),
        Arc::new(
            bollard::Docker::connect_with_http(
                &format!("http://{address}"),
                5,
                bollard::API_DEFAULT_VERSION,
            )
            .unwrap(),
        ),
        Arc::new(temps_dns::DnsRegistry::new(db)),
    );
    let steps = MemberDrop::of_orphan(&manager, &service, &orphan);
    assert!(steps.drop_member(MonitorDrop::Graceful).await.is_err());
    let looked_up = format!("/containers/{}/json", monitor.container_name);
    assert_eq!(
        *asked.lock().unwrap(),
        [
            looked_up.as_str(),
            "/containers/0ld/exec",
            looked_up.as_str(),
            "/containers/0ld/exec"
        ]
    );
    server.abort();
}

/// What an agent answers that is too old to say whether a data volume is left.
const REMOVED_BY_AN_OLDER_AGENT: (&str, &str) = (
    "200 OK",
    r#"{"success":true,"data":"removed","error":null}"#,
);

/// Asked for one container after another, as an older agent: the first is
/// removed, and there is nothing under the name for a second request, which it
/// answers with a failure.
fn older_agent() -> impl Fn(&str) -> (&'static str, &'static str) + Send + 'static {
    let removals = std::sync::atomic::AtomicUsize::new(0);
    move |path| {
        if path == OPERATION {
            return DONE;
        }
        match removals.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
            0 => REMOVED_BY_AN_OLDER_AGENT,
            _ => FAILED,
        }
    }
}

/// The container's name is free on the node once it is gone, and another service
/// may have taken it: an older agent's "removed" is a removal, and nothing more
/// is asked for under the name. Whether the data volume went too is not known, so
/// the member's row goes only with a record that keeps the name from the next
/// member, for an updated agent to clear the volume.
#[tokio::test]
async fn an_older_agent_is_asked_for_a_removal_once() {
    let cluster = Cluster::on_a_worker_answering(older_agent()).await;
    let ran = cluster.remove(1, false, true).await;
    assert_eq!(ran.asked, [OPERATION, MEMBER]);
    assert!(ran.result.is_ok(), "{ran:?}");
    assert!(ran.row_deleted, "{ran:?}");
    let record = ran.recorded.expect("the name stays reserved");
    assert!(record.contains(&cluster.member.container_name), "{record}");
    assert!(record.contains(GONE_CONTAINER_ID), "{record}");
}

/// The same for the container a removed member left on a node that was lost: its
/// record stays.
#[tokio::test]
async fn an_older_agent_is_asked_for_a_leftover_once() {
    let cluster = Cluster::on_a_worker_answering(older_agent()).await;
    let (cleaned, record_deleted) = cluster.clean_up_a_leftover().await;
    assert_eq!(cluster.worker.asked(), [MEMBER]);
    let error = cleaned.expect_err("the volume may be left");
    assert!(
        matches!(&error, MemberStepError::VolumesNotReported { container_name, node_id: 3 }
            if container_name == &cluster.member.container_name),
        "{error:?}"
    );
    assert!(!record_deleted);
}

/// The member of a refused removal gets its status back also when that takes
/// longer than the removal had left: only what is done under the member's name
/// ends at the limit. Its first writes and reads fail here, and their retries
/// alone take 1.2 seconds.
#[tokio::test]
async fn a_refused_removal_is_taken_back_past_its_limit() {
    let cluster = Cluster::on_a_worker_answering(|_| NO_ROUTE).await;
    let left = chrono::Duration::milliseconds(1100);
    let ran = cluster
        .remove_marked_at(
            || Utc::now() - MEMBER_REMOVAL_LIMIT + left,
            &[None, None, None],
            &[None, None, Some("running")],
        )
        .await;
    assert_eq!(ran.asked, [OPERATION]);
    assert!(
        matches!(
            ran.result,
            Err(ExternalServiceError::ServiceOperationUnsupported { .. })
        ),
        "{ran:?}"
    );
    assert!(!ran.row_deleted && ran.status_given_back, "{ran:?}");
}

/// A worker that removed the container and not its data volume says so: the
/// member is kept, and its next removal clears the volume.
#[tokio::test]
async fn a_member_whose_data_volume_is_left_is_kept() {
    const VOLUME_LEFT: (&str, &str) = (
        "200 OK",
        r#"{"success":true,"data":"removed, but data volumes are left: 'cluster-member-3_data' (volume is in use)","error":null}"#,
    );
    let cluster =
        Cluster::on_a_worker_answering(|path| if path == OPERATION { DONE } else { VOLUME_LEFT })
            .await;
    let ran = cluster.remove(1, false, true).await;
    assert!(
        matches!(
            &ran.result,
            Err(ExternalServiceError::ClusterMemberRemovalIncomplete { reason, .. })
                if reason.contains("cluster-member-3_data")
        ),
        "{ran:?}"
    );
    assert_eq!(ran.asked, [OPERATION, MEMBER]);
    assert!(!ran.row_deleted, "{ran:?}");
}
