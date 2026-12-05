// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use crate::remote_service_client::RemoteServiceStatus;
use bollard::models::{ContainerState, ContainerStateStatusEnum};

fn docker_state(status: ContainerStateStatusEnum) -> ContainerState {
    ContainerState {
        status: Some(status),
        ..Default::default()
    }
}

fn not_running() -> MemberContainerState {
    MemberContainerState::NotRunning {
        detail: "exited (exit code 255)".to_string(),
    }
}

/// Regression: after a reboot the monitor's container could not start
/// (Docker could not bind its port) and stayed exited, while its row and
/// its cluster's kept reading `running`.
#[test]
fn a_member_of_a_running_cluster_whose_container_is_down_is_restarted() {
    for observed in [not_running(), MemberContainerState::Missing] {
        for recorded in ["running", MEMBER_EXITED_STATUS] {
            assert_eq!(
                member_watch_decision("running", recorded, &observed),
                MemberWatchDecision::Restart,
                "{recorded} / {observed:?}"
            );
        }
    }
}

#[test]
fn a_running_container_brings_an_exited_member_back_to_running() {
    assert_eq!(
        member_watch_decision(
            "running",
            MEMBER_EXITED_STATUS,
            &MemberContainerState::Running
        ),
        MemberWatchDecision::RecordRunning
    );
    assert_eq!(
        member_watch_decision("running", "running", &MemberContainerState::Running),
        MemberWatchDecision::InStep
    );
}

/// Never start what an operator stopped, or what an action or provisioning
/// is working on.
#[test]
fn operator_stopped_and_busy_clusters_and_members_are_left_alone() {
    for cluster in ["stopped", "stopping", "starting", "creating", "failed"] {
        assert_eq!(
            member_watch_decision(cluster, "running", &not_running()),
            MemberWatchDecision::LeaveAlone,
            "cluster {cluster}"
        );
        assert_eq!(
            member_watch_decision(
                cluster,
                MEMBER_EXITED_STATUS,
                &MemberContainerState::Running
            ),
            MemberWatchDecision::LeaveAlone,
            "cluster {cluster}"
        );
    }
    for member in ["stopped", "pending", "creating", "failed"] {
        assert_eq!(
            member_watch_decision("running", member, &not_running()),
            MemberWatchDecision::LeaveAlone,
            "member {member}"
        );
    }
}

#[test]
fn an_unreadable_or_changing_container_changes_nothing() {
    for observed in [
        MemberContainerState::Unknown {
            reason: "node 3 did not answer".to_string(),
        },
        MemberContainerState::Transitioning {
            state: "restarting".to_string(),
        },
    ] {
        for recorded in ["running", MEMBER_EXITED_STATUS] {
            assert_eq!(
                member_watch_decision("running", recorded, &observed),
                MemberWatchDecision::LeaveAlone
            );
        }
    }
}

/// Docker's error is what tells the operator why the member is down (here,
/// why it could not start), so it is kept in the state.
#[test]
fn a_docker_state_keeps_the_exit_code_and_error() {
    let state = ContainerState {
        status: Some(ContainerStateStatusEnum::EXITED),
        exit_code: Some(255),
        error: Some(
            "failed to bind host port 10.99.0.1:6010/tcp: cannot assign requested address"
                .to_string(),
        ),
        ..Default::default()
    };
    match MemberContainerState::from_docker_state(Some(&state)) {
        MemberContainerState::NotRunning { detail } => {
            assert!(detail.starts_with("exited (exit code 255)"), "{detail}");
            assert!(
                detail.contains("cannot assign requested address"),
                "{detail}"
            );
        }
        other => panic!("expected not running, got {other:?}"),
    }
}

#[test]
fn docker_states_are_classified() {
    use ContainerStateStatusEnum as S;
    assert_eq!(
        MemberContainerState::from_docker_state(Some(&docker_state(S::RUNNING))),
        MemberContainerState::Running
    );
    for down in [S::EXITED, S::DEAD, S::CREATED] {
        assert!(
            matches!(
                MemberContainerState::from_docker_state(Some(&docker_state(down))),
                MemberContainerState::NotRunning { .. }
            ),
            "{down:?}"
        );
    }
    for busy in [S::RESTARTING, S::PAUSED, S::REMOVING] {
        assert!(
            matches!(
                MemberContainerState::from_docker_state(Some(&docker_state(busy))),
                MemberContainerState::Transitioning { .. }
            ),
            "{busy:?}"
        );
    }
    assert!(matches!(
        MemberContainerState::from_docker_state(None),
        MemberContainerState::Unknown { .. }
    ));
}

#[test]
fn agent_states_are_classified() {
    let status = |running, exists: bool| RemoteServiceStatus {
        container_name: "postgres-db-1".to_string(),
        container_id: exists.then(|| "abc".to_string()),
        running,
        health: None,
    };
    assert_eq!(
        MemberContainerState::from_agent_status(&status(true, true)),
        MemberContainerState::Running
    );
    assert!(matches!(
        MemberContainerState::from_agent_status(&status(false, true)),
        MemberContainerState::NotRunning { .. }
    ));
    assert_eq!(
        MemberContainerState::from_agent_status(&status(false, false)),
        MemberContainerState::Missing
    );
}

#[test]
fn restart_delay_doubles_and_is_capped() {
    let secs: Vec<u64> = (1..=8)
        .map(|attempt| member_restart_delay(attempt).as_secs())
        .collect();
    assert_eq!(secs, vec![30, 60, 120, 240, 300, 300, 300, 300]);
    assert_eq!(member_restart_delay(u32::MAX), MEMBER_RESTART_MAX_DELAY);
    assert_eq!(member_restart_delay(0), MEMBER_RESTART_BASE_DELAY);
}

#[test]
fn backoff_lets_one_attempt_through_per_delay() {
    let backoff = MemberRestartBackoff::default();
    let start = Instant::now();
    assert_eq!(backoff.gate(7, start), RestartGate::Attempt { attempt: 1 });

    assert_eq!(backoff.record_attempt(7, start), Duration::from_secs(30));
    assert_eq!(
        backoff.gate(7, start + Duration::from_secs(10)),
        RestartGate::Wait {
            remaining: Duration::from_secs(20)
        }
    );
    let second = start + Duration::from_secs(30);
    assert_eq!(backoff.gate(7, second), RestartGate::Attempt { attempt: 2 });

    assert_eq!(backoff.record_attempt(7, second), Duration::from_secs(60));
    assert!(matches!(
        backoff.gate(7, second + Duration::from_secs(59)),
        RestartGate::Wait { .. }
    ));
    assert_eq!(
        backoff.gate(7, second + Duration::from_secs(60)),
        RestartGate::Attempt { attempt: 3 }
    );
    // Members back off independently.
    assert_eq!(backoff.gate(8, second), RestartGate::Attempt { attempt: 1 });
}

/// A member that starts and exits again right away keeps backing off; one
/// that stays up long enough starts over.
#[test]
fn backoff_resets_only_after_the_member_stays_up() {
    let backoff = MemberRestartBackoff::default();
    let start = Instant::now();
    backoff.record_attempt(7, start);
    backoff.record_attempt(7, start + Duration::from_secs(30));

    backoff.observed_running(7, start + Duration::from_secs(60));
    assert_eq!(
        backoff.gate(7, start + Duration::from_secs(90)),
        RestartGate::Attempt { attempt: 3 }
    );

    let later = start + Duration::from_secs(30) + MEMBER_RESTART_STABLE_AFTER;
    backoff.observed_running(7, later);
    assert!(backoff.is_empty());
    assert_eq!(backoff.gate(7, later), RestartGate::Attempt { attempt: 1 });
}

#[test]
fn backoff_drops_entries_nobody_touched_for_an_hour() {
    let backoff = MemberRestartBackoff::default();
    let start = Instant::now();
    backoff.record_attempt(1, start);
    backoff.record_attempt(2, start + Duration::from_secs(1800));
    backoff.prune(start + Duration::from_secs(3600));
    assert_eq!(backoff.len(), 1);
    assert_eq!(
        backoff.gate(1, start + Duration::from_secs(3600)),
        RestartGate::Attempt { attempt: 1 }
    );
}

#[test]
fn the_report_says_what_was_down_and_what_temps_did() {
    let down = |outcome| DownMember {
        member_id: 1,
        container_name: "postgres-orders-monitor".to_string(),
        role: "monitor".to_string(),
        node_id: None,
        state: "exited (exit code 255): cannot assign requested address".to_string(),
        outcome,
    };
    assert_eq!(ClusterMemberWatchReport::default().summary(), None);

    let started = ClusterMemberWatchReport {
        down: vec![down(MemberRestartOutcome::Started { attempt: 1 })],
        recovered: Vec::new(),
    };
    assert_eq!(
        started.summary().as_deref(),
        Some(
            "cluster member 'postgres-orders-monitor' (monitor) was not running: exited (exit \
             code 255): cannot assign requested address; Temps started it again (attempt 1)"
        )
    );

    let failed = down(MemberRestartOutcome::Failed {
        attempt: 2,
        reason: "no such container".to_string(),
        retry_in: Duration::from_secs(60),
    })
    .summary();
    assert!(
        failed.ends_with(
            "Temps could not start it (attempt 2): no such container; next attempt in 60s"
        ),
        "{failed}"
    );

    let mut on_worker = down(MemberRestartOutcome::Waiting {
        retry_in: Duration::from_secs(45),
    });
    on_worker.node_id = Some(3);
    let waiting = on_worker.summary();
    assert!(
        waiting.contains("(monitor) on node 3 was not running"),
        "{waiting}"
    );
    assert!(waiting.ends_with("next start attempt in 45s"), "{waiting}");
}

/// Regression: a member restart (or a Start) whose process died left the
/// cluster held for good, so it was never checked or healed again. The two
/// claims are told apart: an interrupted Start is finished, not just
/// relabelled `running` while members it never reached stay stopped.
#[test]
fn abandoned_cluster_claims_are_told_apart() {
    let now = Utc::now();
    let stale = now - CLUSTER_CLAIM_STALE_AFTER - chrono::Duration::minutes(1);
    let fresh = now - chrono::Duration::minutes(1);
    assert_eq!(
        abandoned_cluster_claim("cluster", MEMBER_RESTART_CLAIM_STATUS, stale, now),
        Some(AbandonedClaim::MemberRestart)
    );
    assert_eq!(
        abandoned_cluster_claim("cluster", "starting", stale, now),
        Some(AbandonedClaim::Start)
    );
    assert_eq!(
        abandoned_cluster_claim("cluster", "starting", now - CLUSTER_CLAIM_STALE_AFTER, now),
        Some(AbandonedClaim::Start)
    );
    for status in [MEMBER_RESTART_CLAIM_STATUS, "starting"] {
        assert_eq!(abandoned_cluster_claim("cluster", status, fresh, now), None);
    }
    // A stop may have stopped members for an operator: theirs to finish.
    assert_eq!(
        abandoned_cluster_claim("cluster", "stopping", stale, now),
        None
    );
    assert_eq!(
        abandoned_cluster_claim("cluster", "running", stale, now),
        None
    );
    // A standalone service's `starting` is a readiness wait.
    assert_eq!(
        abandoned_cluster_claim("standalone", "starting", stale, now),
        None
    );
}

#[cfg(feature = "docker-tests")]
mod docker {
    use super::*;
    use crate::services::test_support::*;
    use bollard::query_parameters::{
        CreateContainerOptionsBuilder, InspectContainerOptions, RemoveContainerOptions,
    };
    use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};

    const IMAGE: &str = "busybox:1.36";

    /// Removes the test's containers however the test ends.
    struct Containers {
        docker: std::sync::Arc<bollard::Docker>,
        names: Vec<String>,
    }

    impl Drop for Containers {
        fn drop(&mut self) {
            let docker = self.docker.clone();
            let names = std::mem::take(&mut self.names);
            // Drop runs inside the test's runtime: clean up on a thread with
            // its own runtime so this never blocks the one it is called on.
            let _ = std::thread::spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                runtime.block_on(async {
                    for name in names {
                        let _ = docker
                            .remove_container(
                                &name,
                                Some(RemoveContainerOptions {
                                    force: true,
                                    v: true,
                                    ..Default::default()
                                }),
                            )
                            .await;
                    }
                });
            })
            .join();
        }
    }

    fn unique(prefix: &str) -> String {
        format!(
            "{prefix}-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..10]
        )
    }

    /// A stopped container named `name`, standing in for a member whose
    /// container exited.
    async fn exited_container(containers: &mut Containers, name: &str) {
        temps_docker_util::pull_image(&containers.docker, temps_docker_util::PullSpec::new(IMAGE))
            .await
            .expect("pull the test image");
        containers
            .docker
            .create_container(
                Some(CreateContainerOptionsBuilder::new().name(name).build()),
                bollard::models::ContainerCreateBody {
                    image: Some(IMAGE.to_string()),
                    cmd: Some(vec!["sleep".to_string(), "300".to_string()]),
                    ..Default::default()
                },
            )
            .await
            .expect("create the member container");
        containers.names.push(name.to_string());
    }

    async fn is_running(containers: &Containers, name: &str) -> bool {
        containers
            .docker
            .inspect_container(name, None::<InspectContainerOptions>)
            .await
            .ok()
            .and_then(|info| info.state)
            .and_then(|state| state.running)
            .unwrap_or(false)
    }

    async fn member_status(manager: &ExternalServiceManager, service_id: i32) -> String {
        manager
            .get_service_members(service_id)
            .await
            .unwrap()
            .into_iter()
            .next()
            .expect("one member")
            .status
    }

    fn containers_for(manager: &ExternalServiceManager) -> Containers {
        Containers {
            docker: manager.docker.get().expect("docker").clone(),
            names: Vec::new(),
        }
    }

    /// The bug end to end: a running cluster's monitor container is down,
    /// the member list reports it `exited` (not `running`), the watch
    /// records that and starts it, and the cluster is `running` again
    /// afterwards.
    #[tokio::test]
    async fn an_exited_member_is_reported_and_started_again() {
        let (manager, _test_db) = setup_test_manager_or_skip!();
        let mut containers = containers_for(&manager);
        let name = unique("heal");
        let service_id =
            insert_cluster_at_auth_version(&manager, &name, None, &[("monitor", "running")]).await;
        let container = format!("postgres-{name}-0");
        exited_container(&mut containers, &container).await;

        let listed = manager
            .get_service_members_with_live_state(service_id)
            .await
            .unwrap();
        assert_eq!(listed[0].status, MEMBER_EXITED_STATUS);

        let backoff = MemberRestartBackoff::default();
        let service = manager.get_service(service_id).await.unwrap();
        let report = manager.watch_cluster_members(&service, &backoff).await;

        assert_eq!(report.down.len(), 1, "{report:?}");
        assert_eq!(
            report.down[0].outcome,
            MemberRestartOutcome::Started { attempt: 1 }
        );
        assert!(is_running(&containers, &container).await);
        assert_eq!(member_status(&manager, service_id).await, "running");
        assert_eq!(
            manager.get_service(service_id).await.unwrap().status,
            "running",
            "the cluster is released after the restart"
        );

        // Next tick: in step, nothing to report.
        let report = manager.watch_cluster_members(&service, &backoff).await;
        assert_eq!(report, ClusterMemberWatchReport::default());
    }

    /// A cluster an operator stopped, and a member an operator stopped in
    /// a running cluster, are never started.
    #[tokio::test]
    async fn an_operator_stopped_cluster_or_member_is_left_alone() {
        let (manager, _test_db) = setup_test_manager_or_skip!();
        let mut containers = containers_for(&manager);
        let backoff = MemberRestartBackoff::default();

        // The whole cluster stopped through Temps.
        let name = unique("stopped");
        let service_id =
            insert_cluster_at_auth_version(&manager, &name, None, &[("monitor", "stopped")]).await;
        let container = format!("postgres-{name}-0");
        exited_container(&mut containers, &container).await;
        external_services::ActiveModel {
            id: Set(service_id),
            status: Set("stopped".to_string()),
            ..Default::default()
        }
        .update(manager.db.as_ref())
        .await
        .unwrap();
        let service = manager.get_service(service_id).await.unwrap();
        let report = manager.watch_cluster_members(&service, &backoff).await;
        assert_eq!(report, ClusterMemberWatchReport::default());
        assert!(!is_running(&containers, &container).await);
        assert_eq!(member_status(&manager, service_id).await, "stopped");

        // A running cluster whose member is recorded stopped.
        let name = unique("member-stopped");
        let service_id =
            insert_cluster_at_auth_version(&manager, &name, None, &[("monitor", "stopped")]).await;
        let container = format!("postgres-{name}-0");
        exited_container(&mut containers, &container).await;
        let service = manager.get_service(service_id).await.unwrap();
        assert_eq!(service.status, "running");
        let report = manager.watch_cluster_members(&service, &backoff).await;
        assert_eq!(report, ClusterMemberWatchReport::default());
        assert!(!is_running(&containers, &container).await);
        assert_eq!(member_status(&manager, service_id).await, "stopped");
        assert!(backoff.is_empty());
    }

    /// A member that cannot be started is reported with the reason, and is
    /// not tried again until its backoff has passed.
    #[tokio::test]
    async fn a_member_that_cannot_start_backs_off() {
        let (manager, _test_db) = setup_test_manager_or_skip!();
        let name = unique("missing");
        // No container at all: the start fails.
        let service_id =
            insert_cluster_at_auth_version(&manager, &name, None, &[("monitor", "running")]).await;
        let backoff = MemberRestartBackoff::default();
        let service = manager.get_service(service_id).await.unwrap();

        let report = manager.watch_cluster_members(&service, &backoff).await;
        assert_eq!(report.down.len(), 1, "{report:?}");
        match &report.down[0].outcome {
            MemberRestartOutcome::Failed {
                attempt, retry_in, ..
            } => {
                assert_eq!(*attempt, 1);
                assert_eq!(*retry_in, MEMBER_RESTART_BASE_DELAY);
            }
            other => panic!("expected a failed start, got {other:?}"),
        }
        assert_eq!(
            member_status(&manager, service_id).await,
            MEMBER_EXITED_STATUS
        );
        assert_eq!(
            manager.get_service(service_id).await.unwrap().status,
            "running"
        );

        let report = manager.watch_cluster_members(&service, &backoff).await;
        assert!(
            matches!(
                report.down[0].outcome,
                MemberRestartOutcome::Waiting { retry_in } if retry_in <= MEMBER_RESTART_BASE_DELAY
            ),
            "{report:?}"
        );
    }

    /// While an operator's Stop or Start holds the cluster, the watch does
    /// not take it.
    #[tokio::test]
    async fn the_restart_claim_requires_a_running_cluster() {
        let (manager, _test_db) = setup_test_manager_or_skip!();
        let name = unique("claim");
        let service_id =
            insert_cluster_at_auth_version(&manager, &name, None, &[("monitor", "running")]).await;
        for held in ["stopping", "starting", "stopped"] {
            external_services::ActiveModel {
                id: Set(service_id),
                status: Set(held.to_string()),
                ..Default::default()
            }
            .update(manager.db.as_ref())
            .await
            .unwrap();
            assert!(manager
                .claim_running_cluster_for_member_restart(service_id)
                .await
                .unwrap()
                .is_none());
            assert_eq!(manager.get_service(service_id).await.unwrap().status, held);
        }
        assert!(manager
            .claim_running_cluster_for_member_restart(i32::MAX)
            .await
            .unwrap()
            .is_none());
    }

    /// Regression: a Stop that stopped a member and then failed on another
    /// hands the cluster back as `running` with that member `stopped`. A
    /// watch that read the member before the Stop must not start it.
    #[tokio::test]
    async fn a_member_stopped_after_it_was_read_is_not_started() {
        let (manager, _test_db) = setup_test_manager_or_skip!();
        let mut containers = containers_for(&manager);
        let name = unique("race");
        let service_id =
            insert_cluster_at_auth_version(&manager, &name, None, &[("monitor", "exited")]).await;
        let container = format!("postgres-{name}-0");
        exited_container(&mut containers, &container).await;
        let service = manager.get_service(service_id).await.unwrap();
        // Read as the watch read it, before the Stop.
        let read = service_members::Entity::find()
            .filter(service_members::Column::ServiceId.eq(service_id))
            .one(manager.db.as_ref())
            .await
            .unwrap()
            .expect("the member");
        // The Stop records it stopped and gives the cluster back as running.
        service_members::ActiveModel {
            id: Set(read.id),
            status: Set("stopped".to_string()),
            ..Default::default()
        }
        .update(manager.db.as_ref())
        .await
        .unwrap();

        let backoff = MemberRestartBackoff::default();
        let down = manager
            .restart_down_members(&service, vec![(&read, "exited".to_string())], &backoff)
            .await;

        assert_eq!(
            down[0].outcome,
            MemberRestartOutcome::Skipped {
                reason: "the member is now 'stopped'".to_string()
            }
        );
        assert!(!is_running(&containers, &container).await);
        assert_eq!(member_status(&manager, service_id).await, "stopped");
        assert_eq!(
            manager.get_service(service_id).await.unwrap().status,
            "running"
        );
    }

    /// Set cluster `service_id` to `status`, last changed `age` ago, and
    /// return its row. `update_many`: a model save would stamp `updated_at`
    /// with now.
    async fn hold_cluster(
        manager: &ExternalServiceManager,
        service_id: i32,
        status: &str,
        age: chrono::Duration,
    ) -> external_services::Model {
        external_services::Entity::update_many()
            .col_expr(
                external_services::Column::Status,
                sea_orm::sea_query::Expr::value(status),
            )
            .col_expr(
                external_services::Column::UpdatedAt,
                sea_orm::sea_query::Expr::value(Utc::now() - age),
            )
            .filter(external_services::Column::Id.eq(service_id))
            .exec(manager.db.as_ref())
            .await
            .unwrap();
        manager.get_service(service_id).await.unwrap()
    }

    /// A cluster left `restarting` by a member restart that died goes back
    /// to `running` once the claim is stale, and not before.
    #[tokio::test]
    async fn an_abandoned_member_restart_claim_is_returned_to_running() {
        let (manager, _test_db) = setup_test_manager_or_skip!();
        let name = unique("abandoned");
        let service_id =
            insert_cluster_at_auth_version(&manager, &name, None, &[("monitor", "running")]).await;

        let fresh = hold_cluster(
            &manager,
            service_id,
            MEMBER_RESTART_CLAIM_STATUS,
            chrono::Duration::minutes(1),
        )
        .await;
        assert_eq!(manager.recover_abandoned_cluster_claim(&fresh).await, None);
        assert_eq!(
            manager.get_service(service_id).await.unwrap().status,
            MEMBER_RESTART_CLAIM_STATUS
        );

        let stale = hold_cluster(
            &manager,
            service_id,
            MEMBER_RESTART_CLAIM_STATUS,
            CLUSTER_CLAIM_STALE_AFTER + chrono::Duration::minutes(1),
        )
        .await;
        assert_eq!(
            manager.recover_abandoned_cluster_claim(&stale).await,
            Some(AbandonedClaim::MemberRestart)
        );
        assert_eq!(
            manager.get_service(service_id).await.unwrap().status,
            "running"
        );
        manager.stop_role_reconciler(service_id).await;
    }

    /// Regression: an operator's Start of a stopped cluster that died before
    /// reaching every member was relabelled `running` while those members
    /// stayed stopped. It is finished instead: the member runs and is
    /// recorded running, and so is the cluster.
    #[tokio::test]
    async fn an_interrupted_start_is_finished() {
        let (manager, _test_db) = setup_test_manager_or_skip!();
        let mut containers = containers_for(&manager);
        let name = unique("interrupted");
        let service_id =
            insert_cluster_at_auth_version(&manager, &name, None, &[("monitor", "stopped")]).await;
        let container = format!("postgres-{name}-0");
        exited_container(&mut containers, &container).await;
        let stale = hold_cluster(
            &manager,
            service_id,
            "starting",
            CLUSTER_CLAIM_STALE_AFTER + chrono::Duration::minutes(1),
        )
        .await;

        assert_eq!(
            manager.recover_abandoned_cluster_claim(&stale).await,
            Some(AbandonedClaim::Start)
        );
        assert!(is_running(&containers, &container).await);
        assert_eq!(member_status(&manager, service_id).await, "running");
        assert_eq!(
            manager.get_service(service_id).await.unwrap().status,
            "running"
        );
        manager.stop_role_reconciler(service_id).await;
    }
}
