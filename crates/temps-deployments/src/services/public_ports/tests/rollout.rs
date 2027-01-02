// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A port passing from one deployment to the next, with a container runtime
//! that only remembers what runs.

use std::collections::BTreeMap;
use std::time::Duration;

use temps_deployer::{ContainerDeployer, ContainerInfo, ContainerStatus, DeployerError};
use temps_entities::workload_public_ports::PublicPortState;
use temps_entities::{deployments, public_port_handovers as handovers};

use super::*;
use crate::services::public_ports::{FormerPorts, PublicPortRollout};
use crate::services::services::tests::MockContainerDeployer;

#[derive(Default)]
struct Runtime {
    /// Every container there is, and whether it runs.
    containers: Mutex<BTreeMap<String, bool>>,
    /// Starting a container fails while this holds its name.
    broken: Mutex<Option<String>>,
    /// This one starts, and is gone at the next look.
    exits: Mutex<Option<String>>,
    /// What was started, and whether it still ran then.
    starts: Mutex<Vec<(String, bool)>>,
    graces: Mutex<Vec<u64>>,
}

impl Runtime {
    fn run(&self, id: &str) {
        self.containers.lock().unwrap().insert(id.into(), true);
    }

    fn running(&self) -> Vec<String> {
        let containers = self.containers.lock().unwrap();
        let running = containers.iter().filter(|(_, runs)| **runs);
        running.map(|(id, _)| id.clone()).collect()
    }

    fn set(&self, id: &str, runs: bool) -> Result<(), DeployerError> {
        match self.containers.lock().unwrap().get_mut(id) {
            Some(state) => {
                *state = runs;
                Ok(())
            }
            None => Err(DeployerError::ContainerNotFound(id.into())),
        }
    }

    fn deployer(self: &Arc<Self>) -> Arc<dyn ContainerDeployer> {
        let mut deployer = MockContainerDeployer::new();
        let of = self.clone();
        deployer.expect_get_container_info().returning(move |id| {
            let containers = of.containers.lock().unwrap();
            let runs = *containers
                .get(id)
                .ok_or_else(|| DeployerError::ContainerNotFound(id.into()))?;
            let port = |host_port, container_port, host_ip: &str| temps_deployer::PortMapping {
                host_port,
                container_port,
                protocol: temps_deployer::Protocol::Tcp,
                host_ip: Some(host_ip.into()),
            };
            Ok(ContainerInfo {
                container_id: id.into(),
                status: if runs {
                    ContainerStatus::Running
                } else {
                    ContainerStatus::Exited
                },
                // The public one first, as Docker may list it.
                ports: vec![
                    port(20007, 3000, "203.0.113.7"),
                    port(41999, 3000, "127.0.0.1"),
                ],
                exit_code: (!runs).then_some(137),
                ..Default::default()
            })
        });
        let of = self.clone();
        deployer
            .expect_stop_container_with_grace()
            .returning(move |id, grace| {
                of.graces.lock().unwrap().push(grace.as_secs());
                of.set(id, false)
            });
        let of = self.clone();
        deployer
            .expect_stop_container()
            .returning(move |id| of.set(id, false));
        let of = self.clone();
        deployer.expect_start_container().returning(move |id| {
            if of.broken.lock().unwrap().as_deref() == Some(id) {
                return Err(DeployerError::Other("port is already allocated".into()));
            }
            let ran = of.running().iter().any(|running| running == id);
            of.starts.lock().unwrap().push((id.into(), ran));
            of.set(id, of.exits.lock().unwrap().as_deref() != Some(id))
        });
        Arc::new(deployer)
    }
}

struct Rig {
    f: Fixture,
    runtime: Arc<Runtime>,
    rollout: Arc<PublicPortRollout>,
}

impl Rig {
    /// STAGING with an open port, served by the returned deployment.
    async fn serving() -> Option<(Self, i32)> {
        let f = fixture().await?;
        let db = f.db();
        let runtime = Arc::new(Runtime::default());
        let server_config = temps_config::ServerConfig::new(
            "127.0.0.1:8080".to_string(),
            "postgresql://test:test@localhost:5432/test".to_string(),
            None,
            None,
        )
        .unwrap();
        let (queue, _receiver) =
            temps_queue::BroadcastQueueService::create_job_queue_arc_with_receiver(8);
        let rollout = Arc::new(PublicPortRollout::new(
            db.clone(),
            f.ports.clone(),
            runtime.deployer(),
            Arc::new(temps_config::ConfigService::new(
                Arc::new(server_config),
                db,
            )),
            Arc::new(temps_core::EncryptionService::new(&"ab".repeat(32)).unwrap()),
            queue,
        ));
        let rig = Self {
            f,
            runtime,
            rollout,
        };
        rig.claim(20007).await;
        let first = rig.deploy("first").await;
        rig.go_live(first).await;
        assert_eq!(
            rig.ports().await,
            [(20007, PublicPortState::Active, Some(first))]
        );
        Some((rig, first))
    }

    async fn claim(&self, port: u16) {
        let request = NewClaim {
            name: format!("port-{port}"),
            service_name: None,
            transports: vec![PublicPortTransport::Udp],
            container_port: 7777,
            public_port: Some(port),
            node: None,
            acknowledge_unprotected: false,
        };
        self.f
            .ports
            .claim(workload(STAGING), request)
            .await
            .unwrap();
    }

    /// What a deployment does up to its container running: the ports, the
    /// stop, the create.
    async fn deploy(&self, container: &str) -> i32 {
        let id = self.begin().await;
        self.take_over(id).await;
        self.create(id, container).await;
        id
    }

    async fn begin(&self) -> i32 {
        let now = chrono::Utc::now();
        deployments::ActiveModel {
            project_id: Set(PROJECT),
            environment_id: Set(STAGING),
            slug: Set(format!("rollout-{}", uuid::Uuid::new_v4().simple())),
            state: Set("running".to_string()),
            metadata: Set(Some(Default::default())),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(self.f.db().as_ref())
        .await
        .unwrap()
        .id
    }

    async fn take_over(&self, id: i32) {
        self.rollout.take_up(STAGING, id).await.unwrap();
        let stopping = self.rollout.begin_stop(STAGING, id).await.unwrap();
        let grace = self.rollout.stop_grace(STAGING).await;
        stopping.stop(grace).await.unwrap();
    }

    async fn create(&self, id: i32, container: &str) {
        assert_eq!(
            self.runtime.running(),
            Vec::<String>::new(),
            "nothing may hold the port when its next holder starts"
        );
        self.add(id, container).await;
    }

    async fn add(&self, id: i32, container: &str) {
        self.runtime.run(container);
        let now = chrono::Utc::now();
        deployment_containers::ActiveModel {
            deployment_id: Set(id),
            container_id: Set(container.to_string()),
            container_name: Set(container.to_string()),
            container_port: Set(Some(3000)),
            host_port: Set(Some(41000)),
            status: Set(Some("running".to_string())),
            created_at: Set(now),
            deployed_at: Set(now),
            ..Default::default()
        }
        .insert(self.f.db().as_ref())
        .await
        .unwrap();
    }

    async fn go_live(&self, id: i32) {
        environments::ActiveModel {
            id: Set(STAGING),
            current_deployment_id: Set(Some(id)),
            ..Default::default()
        }
        .update(self.f.db().as_ref())
        .await
        .unwrap();
        self.state(id, "deployed").await;
        self.rollout.finish(id, None).await;
    }

    async fn state(&self, id: i32, state: &str) {
        deployments::ActiveModel {
            id: Set(id),
            state: Set(state.to_string()),
            finished_at: Set(Some(chrono::Utc::now())),
            ..Default::default()
        }
        .update(self.f.db().as_ref())
        .await
        .unwrap();
    }

    async fn fail(&self, id: i32, container: &str) {
        self.runtime.set(container, false).unwrap();
        self.state(id, "failed").await;
        self.rollout.finish(id, Some("no health".into())).await;
    }

    /// Tears STAGING down with a runtime that answers every stop like this.
    async fn tear_down(&self, stop: fn(&str) -> Result<(), DeployerError>) {
        let mut deployer = MockContainerDeployer::new();
        deployer
            .expect_stop_container_with_grace()
            .returning(move |id, _| stop(id));
        deployer.expect_remove_container().returning(|_| Ok(()));
        let (queue, _receiver) =
            temps_queue::BroadcastQueueService::create_job_queue_arc_with_receiver(8);
        let service = crate::services::services::tests::create_cleanup_service_with_queue(
            self.f.db(),
            Arc::new(deployer),
            queue,
        );
        service.set_public_ports(self.rollout.clone());
        service
            .teardown_environment(PROJECT, STAGING)
            .await
            .unwrap()
    }

    async fn claims(&self) -> Vec<workload_public_ports::Model> {
        workload_public_ports::Entity::find()
            .filter(workload_public_ports::Column::WorkloadId.eq(i64::from(STAGING)))
            .order_by_asc(workload_public_ports::Column::PublicPort)
            .all(self.f.db().as_ref())
            .await
            .unwrap()
    }

    async fn ports(&self) -> Vec<(i32, PublicPortState, Option<i32>)> {
        let claims = self.claims().await.into_iter();
        claims
            .map(|claim| (claim.public_port, claim.state, claim.deployment_id))
            .collect()
    }

    async fn container(&self, id: &str) -> deployment_containers::Model {
        deployment_containers::Entity::find()
            .filter(deployment_containers::Column::ContainerId.eq(id))
            .one(self.f.db().as_ref())
            .await
            .unwrap()
            .unwrap()
    }

    async fn handover(&self) -> Option<handovers::Model> {
        handovers::Entity::find_by_id(STAGING)
            .one(self.f.db().as_ref())
            .await
            .unwrap()
    }

    async fn interrupted(&self) -> Vec<i32> {
        let found = self
            .rollout
            .interrupted(chrono::Utc::now() + chrono::Duration::minutes(1))
            .await
            .unwrap();
        found.iter().map(|one| one.deployment_id).collect()
    }
}

#[tokio::test]
async fn the_old_version_stops_first_and_the_new_one_keeps_the_port() {
    let Some((rig, _)) = Rig::serving().await else {
        return;
    };
    let second = rig.deploy("second").await;
    assert_eq!(*rig.runtime.graces.lock().unwrap(), [60], "time to save");
    let stopped = rig.container("first").await;
    assert_eq!(stopped.status.as_deref(), Some("stopped"));
    assert_eq!(rig.handover().await.unwrap().deployment_id, second);
    rig.go_live(second).await;
    assert_eq!(rig.runtime.running(), ["second"]);
    assert_eq!(
        rig.ports().await,
        [(20007, PublicPortState::Active, Some(second))]
    );
    assert!(rig.handover().await.is_none());
    assert!(rig.interrupted().await.is_empty());
}

#[tokio::test]
async fn a_failed_deployment_gives_the_port_back_to_what_ran() {
    let Some((rig, first)) = Rig::serving().await else {
        return;
    };
    rig.claim(20008).await;
    let second = rig.deploy("second").await;
    rig.fail(second, "second").await;
    assert_eq!(rig.runtime.running(), ["first"]);
    assert_eq!(
        rig.ports().await,
        [
            (20007, PublicPortState::Active, Some(first)),
            (20008, PublicPortState::Failed, None),
        ],
        "the new port failed, the open one is open"
    );
    let reason = rig.claims().await[1].state_reason.clone().unwrap();
    assert!(reason.contains("no health"), "{reason}");
    let again = rig.container("first").await;
    assert_eq!(again.status.as_deref(), Some("running"));
    assert_eq!(
        again.host_port,
        Some(41999),
        "the route follows the port Docker chose now, never the public one"
    );
    assert!(rig.handover().await.is_none());
    assert!(rig.interrupted().await.is_empty());
}

#[tokio::test]
async fn a_failure_before_the_stop_leaves_the_running_version_alone() {
    let Some((rig, first)) = Rig::serving().await else {
        return;
    };
    let second = rig.begin().await;
    rig.rollout.take_up(STAGING, second).await.unwrap();
    rig.state(second, "failed").await;
    rig.rollout
        .finish(second, Some("image refused".into()))
        .await;
    assert_eq!(rig.runtime.running(), ["first"]);
    assert!(rig.runtime.graces.lock().unwrap().is_empty());
    assert_eq!(
        rig.ports().await,
        [(20007, PublicPortState::Active, Some(first))]
    );
}

#[tokio::test]
async fn a_version_that_does_not_start_again_is_tried_until_it_does() {
    let Some((rig, first)) = Rig::serving().await else {
        return;
    };
    let second = rig.deploy("second").await;
    *rig.runtime.broken.lock().unwrap() = Some("first".into());
    rig.fail(second, "second").await;
    assert!(rig.runtime.running().is_empty());
    let reason = rig.claims().await[0].state_reason.clone().unwrap();
    assert!(
        reason.contains("no health") && reason.contains("already allocated"),
        "{reason}"
    );
    assert!(rig.handover().await.is_some(), "kept for the next pass");
    assert_eq!(rig.interrupted().await, [second]);

    *rig.runtime.broken.lock().unwrap() = None;
    rig.rollout.finish(second, None).await;
    assert_eq!(rig.runtime.running(), ["first"]);
    assert_eq!(
        rig.ports().await,
        [(20007, PublicPortState::Active, Some(first))]
    );
    assert_eq!(rig.claims().await[0].state_reason, None);
    assert!(rig.interrupted().await.is_empty());
}

/// The process died between the stop and the new container going live, which
/// it had already started.
#[tokio::test]
async fn a_handover_cut_off_by_a_restart_is_found_and_finished() {
    let Some((rig, first)) = Rig::serving().await else {
        return;
    };
    let second = rig.deploy("second").await;
    assert!(
        rig.interrupted().await.is_empty(),
        "a deployment that still runs is left to it"
    );
    rig.state(second, "failed").await;
    assert_eq!(
        rig.rollout
            .interrupted(chrono::Utc::now() - chrono::Duration::minutes(2))
            .await
            .unwrap(),
        [],
        "one that just ended may still be cleaning up"
    );
    assert_eq!(rig.interrupted().await, [second]);
    rig.rollout.finish(second, Some("interrupted".into())).await;
    assert_eq!(rig.runtime.running(), ["first"], "never both");
    assert_eq!(
        rig.ports().await,
        [(20007, PublicPortState::Active, Some(first))]
    );
}

#[tokio::test]
async fn a_deployment_overtaken_by_a_later_one_changes_nothing() {
    let Some((rig, first)) = Rig::serving().await else {
        return;
    };
    let second = rig.begin().await;
    rig.take_over(second).await;
    let third = rig.begin().await;
    rig.take_over(third).await;
    // The cancelled one ends while the later one is about to start.
    rig.state(second, "cancelled").await;
    rig.rollout.finish(second, Some("cancelled".into())).await;
    assert!(rig.runtime.running().is_empty());
    assert_eq!(
        rig.ports().await,
        [(20007, PublicPortState::Active, Some(third))]
    );
    // And what the first of them stopped is still known.
    rig.create(third, "third").await;
    rig.fail(third, "third").await;
    assert_eq!(rig.runtime.running(), ["first"]);
    assert_eq!(
        rig.ports().await,
        [(20007, PublicPortState::Active, Some(first))]
    );
}

#[tokio::test]
async fn a_port_given_up_while_open_is_free_once_nothing_publishes_it() {
    let Some((rig, first)) = Rig::serving().await else {
        return;
    };
    // The owner took the port out while `first` publishes it.
    workload_public_ports::Entity::update_many()
        .col_expr(
            workload_public_ports::Column::State,
            sea_orm::sea_query::Expr::value(PublicPortState::Releasing.as_str()),
        )
        .filter(workload_public_ports::Column::DeploymentId.eq(first))
        .exec(rig.f.db().as_ref())
        .await
        .unwrap();
    assert!(
        rig.rollout.stops_first(STAGING).await.unwrap(),
        "the container still publishes it"
    );
    let second = rig.deploy("second").await;
    assert_eq!(rig.ports().await.len(), 1, "held until the new one is live");
    rig.go_live(second).await;
    assert!(rig.ports().await.is_empty());
}

/// A deployment that was to close a port can end with nobody to settle it:
/// cancelled before it began, or cut off by a restart.
#[tokio::test]
async fn a_port_nothing_closes_any_more_says_so() {
    let Some((rig, first)) = Rig::serving().await else {
        return;
    };
    let earlier = rig.begin().await;
    rig.state(earlier, "failed").await;
    workload_public_ports::Entity::update_many()
        .col_expr(
            workload_public_ports::Column::State,
            sea_orm::sea_query::Expr::value(PublicPortState::Releasing.as_str()),
        )
        .col_expr(
            workload_public_ports::Column::UpdatedAt,
            sea_orm::sea_query::Expr::value(chrono::Utc::now()),
        )
        .filter(workload_public_ports::Column::DeploymentId.eq(first))
        .exec(rig.f.db().as_ref())
        .await
        .unwrap();
    assert!(
        rig.interrupted().await.is_empty(),
        "one that ended before the removal was not to close it"
    );
    let second = rig.begin().await;
    assert!(rig.interrupted().await.is_empty(), "this one still may");
    rig.state(second, "cancelled").await;
    assert_eq!(rig.interrupted().await, [second]);
    rig.rollout.finish(second, Some("interrupted".into())).await;
    assert_eq!(
        rig.ports().await,
        [(20007, PublicPortState::Releasing, Some(first))]
    );
    let reason = rig.claims().await[0].state_reason.clone().unwrap();
    assert!(reason.contains("Still open"), "{reason}");
    assert_eq!(rig.runtime.running(), ["first"]);
    assert!(rig.interrupted().await.is_empty(), "said once");
}

/// Docker answers a start before the process behind it has lived a moment.
#[tokio::test]
async fn a_version_that_exits_right_after_its_start_does_not_count_as_back() {
    let Some((rig, first)) = Rig::serving().await else {
        return;
    };
    let second = rig.deploy("second").await;
    *rig.runtime.exits.lock().unwrap() = Some("first".into());
    rig.fail(second, "second").await;
    assert_eq!(
        rig.container("first").await.status.as_deref(),
        Some("stopped")
    );
    let reason = rig.claims().await[0].state_reason.clone().unwrap();
    assert!(
        reason.contains("exited right away with code 137"),
        "{reason}"
    );
    assert_eq!(rig.interrupted().await, [second], "kept for the next pass");

    *rig.runtime.exits.lock().unwrap() = None;
    rig.rollout.finish(second, None).await;
    assert_eq!(rig.runtime.running(), ["first"]);
    assert_eq!(
        rig.ports().await,
        [(20007, PublicPortState::Active, Some(first))]
    );
}

/// Cancelling a deployment drops its job in the middle of the stop, which the
/// container runtime finishes all the same.
#[tokio::test]
async fn a_cancelled_deployment_waits_for_the_stop_it_began() {
    let Some((rig, first)) = Rig::serving().await else {
        return;
    };
    // From before the environment was scaled down to one.
    rig.add(first, "other").await;
    let second = rig.begin().await;
    rig.rollout.take_up(STAGING, second).await.unwrap();
    let stopping = rig.rollout.begin_stop(STAGING, second).await.unwrap();
    assert_eq!(stopping.names().len(), 2);
    tokio::select! {
        biased;
        _ = stopping.stop(Duration::from_secs(60)) => panic!("stopped in no time"),
        () = tokio::task::yield_now() => {}
    }
    assert!(rig.runtime.graces.lock().unwrap().is_empty(), "not yet");
    assert!(
        rig.rollout.changing(STAGING).try_lock().is_err(),
        "until it has stopped them, nobody else may start one"
    );
    rig.state(second, "cancelled").await;
    rig.rollout.finish(second, Some("cancelled".into())).await;
    assert_eq!(
        rig.runtime.graces.lock().unwrap().len(),
        2,
        "both were stopped"
    );
    let mut starts = rig.runtime.starts.lock().unwrap().clone();
    starts.sort();
    assert_eq!(
        starts,
        [("first".to_string(), false), ("other".to_string(), false)],
        "and started again after they had"
    );
    assert_eq!(rig.runtime.running(), ["first", "other"]);
    for container in ["first", "other"] {
        let row = rig.container(container).await;
        assert_eq!(row.status.as_deref(), Some("running"), "{container}");
    }
    assert_eq!(
        rig.ports().await,
        [(20007, PublicPortState::Active, Some(first))]
    );
}

/// The process that asked for the stop is gone, and the container is still
/// saving its world.
#[tokio::test]
async fn a_container_still_stopping_after_a_restart_is_waited_for() {
    let Some((rig, _)) = Rig::serving().await else {
        return;
    };
    let second = rig.begin().await;
    rig.rollout.take_up(STAGING, second).await.unwrap();
    drop(rig.rollout.begin_stop(STAGING, second).await.unwrap());
    let mut row: deployment_containers::ActiveModel = rig.container("first").await.into();
    row.status = Set(Some("stopped".to_string()));
    row.finished_at = Set(Some(chrono::Utc::now()));
    row.update(rig.f.db().as_ref()).await.unwrap();
    rig.state(second, "failed").await;
    let runtime = rig.runtime.clone();
    let exit = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(700)).await;
        runtime.set("first", false).unwrap();
    });
    rig.rollout.finish(second, Some("interrupted".into())).await;
    exit.await.unwrap();
    assert_eq!(
        *rig.runtime.starts.lock().unwrap(),
        [("first".to_string(), false)]
    );
    assert_eq!(rig.runtime.running(), ["first"]);
}

/// The version before could not start again, and the next deployment begins
/// while nothing runs: what was left stopped is its to settle now.
#[tokio::test]
async fn a_deployment_that_stops_nothing_takes_over_what_was_left_stopped() {
    let Some((rig, _)) = Rig::serving().await else {
        return;
    };
    let second = rig.deploy("second").await;
    *rig.runtime.broken.lock().unwrap() = Some("first".into());
    rig.fail(second, "second").await;
    *rig.runtime.broken.lock().unwrap() = None;

    let third = rig.begin().await;
    rig.take_over(third).await;
    assert_eq!(rig.handover().await.unwrap().deployment_id, third);
    // The recovery pass had already seen the second one.
    rig.rollout.finish(second, Some("interrupted".into())).await;
    assert!(rig.runtime.running().is_empty(), "the port stays free");
    rig.create(third, "third").await;
    rig.go_live(third).await;
    assert_eq!(rig.runtime.running(), ["third"]);
    assert_eq!(
        rig.ports().await,
        [(20007, PublicPortState::Active, Some(third))]
    );
    assert!(rig.handover().await.is_none());
}

/// Its containers are removed after the environment is deleted, and until
/// they are they can still publish.
#[tokio::test]
async fn a_deleted_environment_frees_its_ports_with_its_last_container() {
    let Some((rig, first)) = Rig::serving().await else {
        return;
    };
    rig.claim(20008).await;
    let db = rig.f.db();
    environments::ActiveModel {
        id: Set(STAGING),
        deleted_at: Set(Some(chrono::Utc::now())),
        ..Default::default()
    }
    .update(db.as_ref())
    .await
    .unwrap();
    workload_public_ports::release_deleted_environment(db.as_ref(), STAGING)
        .await
        .unwrap();
    let held = [(20007, PublicPortState::Releasing, Some(first))];
    assert_eq!(
        rig.ports().await,
        held,
        "the one nothing published is free at once"
    );
    rig.rollout.torn_down(STAGING).await;
    assert_eq!(rig.ports().await, held);
    // Hidden before it is removed.
    let mut row: deployment_containers::ActiveModel = rig.container("first").await.into();
    row.deleted_at = Set(Some(chrono::Utc::now()));
    row.status = Set(Some("removing".to_string()));
    let row = row.update(db.as_ref()).await.unwrap();
    rig.rollout.torn_down(STAGING).await;
    assert_eq!(rig.ports().await, held);

    let mut row: deployment_containers::ActiveModel = row.into();
    row.status = Set(Some("removed".to_string()));
    row.update(db.as_ref()).await.unwrap();
    rig.rollout.torn_down(STAGING).await;
    assert!(rig.ports().await.is_empty());
}

/// A container that would not stop may still publish the port.
#[tokio::test]
async fn a_teardown_that_could_not_stop_a_container_keeps_its_port() {
    let Some((rig, first)) = Rig::serving().await else {
        return;
    };
    rig.tear_down(|_| Err(DeployerError::Other("the server is away".into())))
        .await;
    assert!(rig.container("first").await.deleted_at.is_none());
    assert_eq!(
        rig.ports().await,
        [(20007, PublicPortState::Active, Some(first))]
    );
    rig.tear_down(|_| Ok(())).await;
    assert!(rig.container("first").await.deleted_at.is_some());
    assert_eq!(rig.ports().await, [(20007, PublicPortState::Pending, None)]);
}

/// Somebody removed the container with Docker: it holds nothing any more, and
/// trying again would find no more than this.
#[tokio::test]
async fn a_teardown_closes_the_port_of_a_container_that_is_already_gone() {
    let Some((rig, _)) = Rig::serving().await else {
        return;
    };
    rig.tear_down(|id| Err(DeployerError::ContainerNotFound(id.into())))
        .await;
    assert!(rig.container("first").await.deleted_at.is_some());
    assert_eq!(rig.ports().await, [(20007, PublicPortState::Pending, None)]);
}

#[tokio::test]
async fn a_torn_down_environment_keeps_its_ports_closed() {
    let Some((rig, first)) = Rig::serving().await else {
        return;
    };
    rig.rollout.torn_down(STAGING).await;
    assert_eq!(
        rig.ports().await,
        [(20007, PublicPortState::Active, Some(first))],
        "its container is still there"
    );
    let mut row: deployment_containers::ActiveModel = rig.container("first").await.into();
    row.deleted_at = Set(Some(chrono::Utc::now()));
    row.update(rig.f.db().as_ref()).await.unwrap();
    rig.rollout.torn_down(STAGING).await;
    assert_eq!(rig.ports().await, [(20007, PublicPortState::Pending, None)]);
}

/// A public port that was removed leaves no claim, and the image still has it
/// in its `EXPOSE`. What ran before tells it from where the app answers HTTP.
/// Only what really ran counts, or trying a broken deployment again would
/// change the answer.
#[tokio::test]
async fn a_removed_public_port_is_remembered_by_what_ran() {
    use crate::services::runtime_health::{save_revision, EffectiveProbeRevision};

    let Some((rig, first)) = Rig::serving().await else {
        return;
    };
    let former = |id: i32| rig.rollout.former_ports(STAGING, id);
    let set_port = |container: &'static str, port: Option<i32>| {
        let rig = &rig;
        async move {
            let mut row: deployment_containers::ActiveModel = rig.container(container).await.into();
            row.container_port = Set(port);
            row.update(rig.f.db().as_ref()).await.unwrap();
        }
    };
    let recorded = |id: i32, public: Vec<u16>| {
        let db = rig.f.db();
        async move {
            let mut revision =
                EffectiveProbeRevision::resolve(&Default::default(), None, None, "automatic", 1);
            revision.public_tcp_ports = public;
            save_revision(db.as_ref(), PROJECT, STAGING, id, revision)
                .await
                .unwrap();
        }
    };

    // A worker that never had a public TCP port.
    set_port("first", None).await;
    recorded(first, Vec::new()).await;
    let second = rig.begin().await;
    assert_eq!(former(second).await.unwrap(), FormerPorts::default());

    // A game, once it ran, also when its container is gone or its
    // environment was stopped.
    rig.add(second, "second").await;
    set_port("second", None).await;
    recorded(second, vec![7777, 27015]).await;
    let third = rig.begin().await;
    rig.state(second, "failed").await;
    assert_eq!(former(third).await.unwrap(), FormerPorts::default());
    let mut row: deployment_containers::ActiveModel = rig.container("second").await.into();
    row.deleted_at = Set(Some(chrono::Utc::now()));
    row.update(rig.f.db().as_ref()).await.unwrap();
    for state in ["completed", "deployed", "paused", "stopped"] {
        rig.state(second, state).await;
        let ports = former(third).await.unwrap();
        assert_eq!(ports.public_tcp, [7777, 27015], "{state}");
        assert!(ports.only_public(), "{state}");
    }
    // Recorded again with the next version, or it would be forgotten after
    // one deployment.
    assert_eq!(
        rig.rollout.public_tcp_ports(STAGING, third).await.unwrap(),
        [7777, 27015]
    );

    // A website that has a public port beside its own.
    set_port("second", Some(3000)).await;
    let ports = former(third).await.unwrap();
    assert_eq!(ports.public_tcp, [7777, 27015]);
    assert!(!ports.only_public());
}
