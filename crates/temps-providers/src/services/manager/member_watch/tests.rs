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

/// CodeRabbit on #2267: the Engine API requires neither `Status` nor
/// `Running`. With no status, the running flag decides, and with neither
/// nothing is concluded (an exited verdict would start the member).
#[test]
fn a_docker_state_without_status_is_judged_by_its_running_flag() {
    let state = |running| ContainerState {
        status: None,
        running,
        ..Default::default()
    };
    assert_eq!(
        MemberContainerState::from_docker_state(Some(&state(Some(true)))),
        MemberContainerState::Running
    );
    assert!(matches!(
        MemberContainerState::from_docker_state(Some(&state(Some(false)))),
        MemberContainerState::NotRunning { .. }
    ));
    assert!(matches!(
        MemberContainerState::from_docker_state(Some(&state(None))),
        MemberContainerState::Unknown { .. }
    ));
}

/// CodeRabbit on #2267: Docker reports a container it is restarting as
/// running. The agent now sends the lifecycle state, so a worker's member
/// in a transitional state is left to Docker, as a local one is, instead
/// of being recorded running (which reset its backoff).
#[test]
fn an_agent_reported_transitional_state_changes_nothing() {
    let status = |state: &str| RemoteServiceStatus {
        container_name: "postgres-db-1".to_string(),
        container_id: Some("abc".to_string()),
        running: true,
        health: None,
        state: Some(state.to_string()),
        compute_ip: None,
        observed: None,
    };
    for busy in ["restarting", "paused", "removing"] {
        let observed = MemberContainerState::from_agent_status(&status(busy));
        assert_eq!(
            observed,
            MemberContainerState::Transitioning {
                state: busy.to_string()
            }
        );
        assert_eq!(
            member_watch_decision("running", MEMBER_EXITED_STATUS, &observed),
            MemberWatchDecision::LeaveAlone
        );
    }
    assert_eq!(
        MemberContainerState::from_agent_status(&status("running")),
        MemberContainerState::Running
    );
    let exited = RemoteServiceStatus {
        running: false,
        ..status("exited")
    };
    assert_eq!(
        MemberContainerState::from_agent_status(&exited),
        MemberContainerState::NotRunning {
            detail: "exited on its node".to_string()
        }
    );
}

#[test]
fn agent_states_are_classified() {
    // An agent that predates the lifecycle state.
    let status = |running, exists: bool| RemoteServiceStatus {
        container_name: "postgres-db-1".to_string(),
        container_id: exists.then(|| "abc".to_string()),
        running,
        health: None,
        state: None,
        compute_ip: None,
        observed: None,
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

    // Uptime counts from the first check that found it running.
    let later = start + Duration::from_secs(60) + MEMBER_RESTART_STABLE_AFTER;
    backoff.observed_running(7, later - Duration::from_secs(1));
    assert_eq!(backoff.len(), 1);
    backoff.observed_running(7, later);
    assert!(backoff.is_empty());
    assert_eq!(backoff.gate(7, later), RestartGate::Attempt { attempt: 1 });
}

/// CodeRabbit on #2267: a start that failed, followed by ten minutes in
/// which the member could not be read, cleared the backoff on the first
/// check that found it running, although it may have come up a second
/// earlier. Uptime is measured from that check, and a down check between
/// running ones starts it over.
#[test]
fn backoff_measures_uptime_from_the_first_running_check() {
    let backoff = MemberRestartBackoff::default();
    let start = Instant::now();
    backoff.record_attempt(7, start);
    backoff.record_attempt(7, start + Duration::from_secs(30));

    // Unreadable for longer than the stable window, then seen running.
    let seen = start + Duration::from_secs(30) + MEMBER_RESTART_STABLE_AFTER;
    backoff.observed_running(7, seen);
    assert_eq!(backoff.len(), 1, "one running check is not uptime");
    assert_eq!(
        backoff.gate(7, seen),
        RestartGate::Attempt { attempt: 3 },
        "a crash right after keeps backing off"
    );

    // Down in between: the window starts again at the next running check.
    backoff.observed_down(7);
    let again = seen + Duration::from_secs(60);
    backoff.observed_running(7, again);
    backoff.observed_running(7, seen + MEMBER_RESTART_STABLE_AFTER);
    assert_eq!(backoff.len(), 1);
    backoff.observed_running(7, again + MEMBER_RESTART_STABLE_AFTER);
    assert!(backoff.is_empty());
}

/// A claim stops being acted on once its last refresh is the self-expiry
/// old, before any other action may take it over.
#[test]
fn a_member_restart_claim_expires_before_it_can_be_taken_over() {
    assert!(
        MEMBER_RESTART_CLAIM_SELF_EXPIRY.as_secs() < CLUSTER_CLAIM_STALE_AFTER.num_seconds() as u64
    );
    assert!(MEMBER_RESTART_TIMEOUT < MEMBER_RESTART_CLAIM_SELF_EXPIRY);
    let now = Instant::now();
    let claim = |age: Duration| MemberRestartClaim {
        service_id: 7,
        refreshed_at: now.checked_sub(age).expect("the clock is past it"),
        token: uuid::Uuid::new_v4(),
    };
    assert!(claim(Duration::ZERO).is_current(now));
    assert!(claim(MEMBER_RESTART_CLAIM_SELF_EXPIRY - Duration::from_secs(1)).is_current(now));
    assert!(!claim(MEMBER_RESTART_CLAIM_SELF_EXPIRY).is_current(now));
}

fn member_info(name: &str, status: &str) -> ServiceMemberInfo {
    crate::services::test_support::service_member_info(1, name, "replica", status)
}

/// CodeRabbit on #2267: the member list read each local member's
/// container in turn with no deadline, so a slow Docker daemon held the
/// response. All reads share one deadline; past it the rows are returned
/// as stored.
#[tokio::test(start_paused = true)]
async fn the_member_overlay_gives_up_at_its_deadline() {
    let mut members = vec![member_info("postgres-db-1", "running")];
    let started = tokio::time::Instant::now();
    overlay_member_states(&mut members, Duration::from_secs(2), |_| async {
        tokio::time::sleep(Duration::from_secs(3600)).await;
        Some(MemberContainerState::Missing)
    })
    .await;
    assert_eq!(started.elapsed(), Duration::from_secs(2));
    assert_eq!(members[0].status, "running");
}

#[tokio::test]
async fn the_member_overlay_marks_down_local_members_exited() {
    let mut members = vec![
        member_info("down", "running"),
        member_info("up", "running"),
        member_info("unreadable", "running"),
        member_info("stopped", "stopped"),
        ServiceMemberInfo {
            node_id: Some(3),
            ..member_info("on-a-worker", "running")
        },
    ];
    overlay_member_states(&mut members, Duration::from_secs(2), |name| async move {
        match name.as_str() {
            "down" | "stopped" | "on-a-worker" => Some(MemberContainerState::Missing),
            "up" => Some(MemberContainerState::Running),
            _ => None,
        }
    })
    .await;
    let statuses: Vec<&str> = members.iter().map(|m| m.status.as_str()).collect();
    assert_eq!(
        statuses,
        vec![
            MEMBER_EXITED_STATUS,
            "running",
            "running",
            "stopped",
            "running"
        ]
    );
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
    use crate::services::manager::cluster_members::RemovalQuorum;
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
                    labels: Some(crate::services::manager::member_ownership::member_labels(
                        name,
                    )),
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

    /// Set cluster `service_id` to `status`, last changed (and its claim
    /// last refreshed) `age` ago, and return its row. `update_many`: a
    /// model save would stamp `updated_at` with now.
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
        // A claim that has a heartbeat is aged by it: age that too. One
        // without (a claim from before the column) stays without.
        external_services::Entity::update_many()
            .col_expr(
                external_services::Column::ClaimHeartbeatAt,
                sea_orm::sea_query::Expr::value(Some(Utc::now() - age)),
            )
            .filter(external_services::Column::Id.eq(service_id))
            .filter(external_services::Column::ClaimHeartbeatAt.is_not_null())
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

    /// The member row of cluster `service_id`'s only member.
    async fn member_at(
        manager: &ExternalServiceManager,
        service_id: i32,
        ordinal: i32,
    ) -> service_members::Model {
        service_members::Entity::find()
            .filter(service_members::Column::ServiceId.eq(service_id))
            .filter(service_members::Column::Ordinal.eq(ordinal))
            .one(manager.db.as_ref())
            .await
            .unwrap()
            .expect("the member")
    }

    /// CodeRabbit on #2287: two removals that both counted the data members
    /// before either held the cluster could both pass the quorum check, and
    /// two lost members could leave the cluster with none. The count is
    /// taken under the row lock and skips members already being removed.
    #[tokio::test]
    async fn concurrent_member_removals_cannot_both_pass_the_quorum_check() {
        let (manager, _test_db) = setup_test_manager_or_skip!();
        let name = unique("quorum-lost");
        let lost = insert_cluster_at_auth_version(
            &manager,
            &name,
            None,
            &[
                ("monitor", "running"),
                ("replica", "unreachable"),
                ("replica", "unreachable"),
            ],
        )
        .await;
        let (first, second) = (
            member_at(&manager, lost, 1).await,
            member_at(&manager, lost, 2).await,
        );
        let admitted = manager
            .hold_member_for_removal(
                lost,
                &first,
                &RemovalQuorum::replaced_by(Some(second.container_name.as_str())),
            )
            .await
            .expect("a lost member of two may go once the other is the primary");
        assert!(!admitted.already_admitted, "a first removal");
        // A provisioning task failing late must not hand the reserved
        // member back to the count.
        manager
            .fail_member(first.id, "late provisioning failure".to_string())
            .await;
        assert_eq!(
            member_at(&manager, lost, 1).await.status,
            MEMBER_REMOVING_STATUS
        );
        let refused = manager
            .hold_member_for_removal(
                lost,
                &second,
                &RemovalQuorum::replaced_by(Some(first.container_name.as_str())),
            )
            .await;
        assert!(
            matches!(
                &refused,
                Err(ExternalServiceError::ParameterValidationFailed { reason, .. })
                    if reason.contains("1 data member(s) that still protect it")
            ),
            "the last data member stays: {refused:?}"
        );
        assert_eq!(member_at(&manager, lost, 2).await.status, "unreachable");
        // CodeRabbit on #2306: `first` is the row as read before the
        // removal above marked it (`unreachable`), as a second, concurrent
        // DELETE would hold it. The hold tells a retry from the row it reads
        // under the lock, so that request keeps the member registered when
        // its drop fails, even with the monitor unreadable.
        assert_eq!(first.status, "unreachable");
        let retried = manager
            .hold_member_for_removal(lost, &first, &RemovalQuorum::replaced_by(None))
            .await
            .expect("a retried removal finishes, even once its node is back");
        assert!(retried.already_admitted, "decided from the locked row");
        use crate::services::manager::cluster_members::{
            removal_not_confirmed, DropFailure, MemberContainer,
        };
        let failed_drop = Err(DropFailure {
            error: ExternalServiceError::InternalError {
                reason: "pg_autoctl drop node failed".to_string(),
            },
            may_have_run: true,
        });
        assert!(
            removal_not_confirmed(
                &failed_drop,
                &MemberContainer::Orphaned,
                false,
                retried.already_admitted,
            )
            .is_some(),
            "a retried removal whose drop failed keeps the member"
        );

        let name = unique("quorum-live");
        let live = insert_cluster_at_auth_version(
            &manager,
            &name,
            None,
            &[
                ("replica", "running"),
                ("replica", "running"),
                ("replica", "running"),
            ],
        )
        .await;
        manager
            .hold_member_for_removal(
                live,
                &member_at(&manager, live, 0).await,
                &RemovalQuorum::replaced_by(None),
            )
            .await
            .expect("one of three may go");
        let refused = manager
            .hold_member_for_removal(
                live,
                &member_at(&manager, live, 1).await,
                &RemovalQuorum::replaced_by(None),
            )
            .await;
        assert!(
            matches!(
                refused,
                Err(ExternalServiceError::ParameterValidationFailed { .. })
            ),
            "a second removal would leave one: {refused:?}"
        );
    }

    /// CodeRabbit on #2287: the lowered floor for a lost member rests on the
    /// primary that replaced it. A writer Temps does not track, or one a
    /// concurrent removal already holds, confirms nothing about the member
    /// that would remain, so the usual floor applies.
    #[tokio::test]
    async fn the_lowered_floor_needs_a_tracked_replacement_not_being_removed() {
        let (manager, _test_db) = setup_test_manager_or_skip!();
        let name = unique("quorum-replacement");
        let service_id = insert_cluster_at_auth_version(
            &manager,
            &name,
            None,
            &[
                ("monitor", "running"),
                ("replica", "unreachable"),
                ("replica", "running"),
                ("replica", "running"),
            ],
        )
        .await;
        let lost = member_at(&manager, service_id, 1).await;
        let promoted = member_at(&manager, service_id, 2).await;
        // CodeRabbit on #2306: the member marked lost protects nothing, so
        // of these three only two count, and neither may go.
        let refused = manager
            .hold_member_for_removal(service_id, &promoted, &RemovalQuorum::replaced_by(None))
            .await;
        assert!(
            matches!(
                &refused,
                Err(ExternalServiceError::ParameterValidationFailed { reason, .. })
                    if reason.contains("2 data member(s) that still protect it")
            ),
            "a member marked lost does not count for another's removal: {refused:?}"
        );
        // A removal of the promoted member already under way (admitted
        // before the other was lost).
        let mut removing: service_members::ActiveModel = promoted.clone().into();
        removing.status = Set(MEMBER_REMOVING_STATUS.to_string());
        removing.update(manager.db.as_ref()).await.unwrap();

        for (replacement, why) in [
            (promoted.container_name.as_str(), "is itself being removed"),
            ("postgres-untracked-9", "is not a member Temps tracks"),
        ] {
            let refused = manager
                .hold_member_for_removal(
                    service_id,
                    &lost,
                    &RemovalQuorum::replaced_by(Some(replacement)),
                )
                .await;
            assert!(
                matches!(
                    &refused,
                    Err(ExternalServiceError::ParameterValidationFailed { reason, .. })
                        if reason.contains("2 data member(s) that still protect it")
                ),
                "a replacement that {why} keeps the usual floor: {refused:?}"
            );
            assert_eq!(
                member_at(&manager, service_id, 1).await.status,
                "unreachable"
            );
        }

        let remaining = member_at(&manager, service_id, 3).await;
        manager
            .hold_member_for_removal(
                service_id,
                &lost,
                &RemovalQuorum::replaced_by(Some(format!("node-{}", remaining.ordinal).as_str())),
            )
            .await
            .expect("a tracked replacement, known by its legacy monitor name, lowers the floor");
    }

    async fn only_member(
        manager: &ExternalServiceManager,
        service_id: i32,
    ) -> service_members::Model {
        service_members::Entity::find()
            .filter(service_members::Column::ServiceId.eq(service_id))
            .one(manager.db.as_ref())
            .await
            .unwrap()
            .expect("the member")
    }

    /// CodeRabbit on #2267: a member restart whose claim went stale and was
    /// taken over (here recovered, then claimed by another watch) must
    /// neither start another member nor release the new holder's claim.
    #[tokio::test]
    async fn a_taken_over_member_restart_claim_starts_and_releases_nothing() {
        let (manager, _test_db) = setup_test_manager_or_skip!();
        let mut containers = containers_for(&manager);
        let name = unique("fenced");
        let service_id =
            insert_cluster_at_auth_version(&manager, &name, None, &[("monitor", "exited")]).await;
        let container = format!("postgres-{name}-0");
        exited_container(&mut containers, &container).await;
        let service = manager.get_service(service_id).await.unwrap();
        let member = only_member(&manager, service_id).await;

        let mut first = manager
            .claim_running_cluster_for_member_restart(service_id)
            .await
            .unwrap()
            .expect("a running cluster is claimed");
        // This watch stalled: its claim went stale in the database and, by
        // its own clock, past the point where it may act on it.
        first.refreshed_at = Instant::now()
            .checked_sub(MEMBER_RESTART_CLAIM_SELF_EXPIRY + Duration::from_secs(1))
            .expect("the clock is past the self-expiry");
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
        let second = manager
            .claim_running_cluster_for_member_restart(service_id)
            .await
            .unwrap()
            .expect("the recovered cluster is claimed again");

        let backoff = MemberRestartBackoff::default();
        let outcome = manager
            .restart_member_under_claim(&service, &member, "exited", &mut first, &backoff)
            .await;
        assert!(
            matches!(
                outcome,
                Err(MemberRestartClaimLost::TakenOver { service_id: id }) if id == service_id
            ),
            "{outcome:?}"
        );
        assert!(!is_running(&containers, &container).await);
        assert!(backoff.is_empty(), "no attempt was made");

        assert!(!manager.release_member_restart_claim(&first).await.unwrap());
        assert_eq!(
            manager.get_service(service_id).await.unwrap().status,
            MEMBER_RESTART_CLAIM_STATUS,
            "the new holder keeps its claim"
        );
        assert!(manager.release_member_restart_claim(&second).await.unwrap());
        assert_eq!(
            manager.get_service(service_id).await.unwrap().status,
            "running"
        );
        manager.stop_role_reconciler(service_id).await;
    }

    /// The claim's token, heartbeat and `updated_at` on cluster `service_id`.
    async fn claim_row(
        manager: &ExternalServiceManager,
        service_id: i32,
    ) -> (
        Option<uuid::Uuid>,
        Option<chrono::DateTime<Utc>>,
        chrono::DateTime<Utc>,
    ) {
        let service = manager.get_service(service_id).await.unwrap();
        (
            service.claim_token,
            service.claim_heartbeat_at,
            service.updated_at,
        )
    }

    /// Hand cluster `service_id`'s claim to another holder: a fresh token
    /// and heartbeat, as a takeover writes.
    async fn take_claim_over(manager: &ExternalServiceManager, service_id: i32) -> uuid::Uuid {
        let token = uuid::Uuid::new_v4();
        external_services::Entity::update_many()
            .col_expr(
                external_services::Column::ClaimToken,
                sea_orm::sea_query::Expr::value(Some(token)),
            )
            .col_expr(
                external_services::Column::ClaimHeartbeatAt,
                sea_orm::sea_query::Expr::value(Some(Utc::now())),
            )
            .filter(external_services::Column::Id.eq(service_id))
            .exec(manager.db.as_ref())
            .await
            .unwrap();
        token
    }

    /// CodeRabbit on #2267: a claim taken over by another member restart
    /// looks the same in the row (`restarting`), so the old holder's
    /// refresh or release would have taken it back. Both are fenced on the
    /// claim's own token, which a takeover replaces, however current the
    /// old holder's own clock says it is.
    #[tokio::test]
    async fn a_member_restart_claim_taken_over_in_the_database_is_not_written_back() {
        let (manager, _test_db) = setup_test_manager_or_skip!();
        let name = unique("dbfence");
        let service_id =
            insert_cluster_at_auth_version(&manager, &name, None, &[("monitor", "running")]).await;
        let mut first = manager
            .claim_running_cluster_for_member_restart(service_id)
            .await
            .unwrap()
            .expect("a running cluster is claimed");
        let new_token = take_claim_over(&manager, service_id).await;
        assert!(first.is_current(Instant::now()), "by its own clock");
        let before = claim_row(&manager, service_id).await;

        assert!(!manager
            .refresh_member_restart_claim(&mut first)
            .await
            .unwrap());
        assert!(!manager.release_member_restart_claim(&first).await.unwrap());
        let service = manager.get_service(service_id).await.unwrap();
        assert_eq!(service.status, MEMBER_RESTART_CLAIM_STATUS);
        assert_eq!(service.claim_token, Some(new_token));
        assert_eq!(
            claim_row(&manager, service_id).await,
            before,
            "the new holder's claim is untouched"
        );
        manager.stop_role_reconciler(service_id).await;
    }

    /// Two stopped members of a cluster `name`, each with an exited
    /// container: the monitor (started first) and the primary.
    async fn two_stopped_members(
        manager: &ExternalServiceManager,
        containers: &mut Containers,
        name: &str,
    ) -> (i32, String, String) {
        let service_id = insert_cluster_at_auth_version(
            manager,
            name,
            None,
            &[("monitor", "stopped"), ("primary", "stopped")],
        )
        .await;
        let monitor = format!("postgres-{name}-0");
        let primary = format!("postgres-{name}-1");
        exited_container(containers, &monitor).await;
        exited_container(containers, &primary).await;
        (service_id, monitor, primary)
    }

    /// CodeRabbit on #2267 and #2293: a Start that stalled and was taken
    /// over kept starting members the new holder now decides about. It
    /// confirms its claim before every member, the first included, so it
    /// starts none.
    #[tokio::test]
    async fn a_taken_over_start_acts_on_no_further_member() {
        let (manager, _test_db) = setup_test_manager_or_skip!();
        let mut containers = containers_for(&manager);
        let name = unique("takenstart");
        let (service_id, monitor, primary) =
            two_stopped_members(&manager, &mut containers, &name).await;
        let (service, claim) = manager
            .claim_cluster(service_id, ClusterLifecycleAction::Start, false)
            .await
            .unwrap();
        // Another action took the cluster over while this Start stalled.
        let new_token = take_claim_over(&manager, service_id).await;

        let error = manager
            .drive_cluster_members(&service, &claim)
            .await
            .expect_err("the Start lost its claim");
        assert!(
            matches!(
                &error,
                ExternalServiceError::ClusterClaimTakenOver { service_id: id, done, .. }
                    if *id == service_id && done == "none"
            ),
            "{error:?}"
        );
        assert!(!is_running(&containers, &monitor).await);
        assert!(!is_running(&containers, &primary).await);
        assert!(!manager
            .release_cluster_claim(&claim, "running", None)
            .await
            .unwrap());
        let service = manager.get_service(service_id).await.unwrap();
        assert_eq!(service.status, "starting");
        assert_eq!(service.claim_token, Some(new_token));
    }

    /// Greptile on #2293: a takeover found after earlier members changed
    /// was reported with "none" done, and the claim was handled as if
    /// nothing had changed. The error names the members already started,
    /// no further member is started, and the new holder keeps the cluster.
    #[tokio::test]
    async fn a_start_taken_over_between_members_reports_what_it_did() {
        use sea_orm::ConnectionTrait;
        let (manager, _test_db) = setup_test_manager_or_skip!();
        let mut containers = containers_for(&manager);
        let name = unique("between");
        let (service_id, monitor, primary) =
            two_stopped_members(&manager, &mut containers, &name).await;
        let (service, claim) = manager
            .claim_cluster(service_id, ClusterLifecycleAction::Start, false)
            .await
            .unwrap();
        // Another action takes the cluster over as soon as the first member
        // is recorded running.
        manager
            .db
            .execute_unprepared(
                "CREATE FUNCTION take_over_cluster() RETURNS trigger AS $$ \
                 BEGIN IF NEW.status = 'running' THEN \
                 UPDATE external_services SET claim_token = gen_random_uuid() \
                 WHERE id = NEW.service_id; \
                 END IF; RETURN NEW; END $$ LANGUAGE plpgsql; \
                 CREATE TRIGGER take_over_cluster AFTER UPDATE ON service_members \
                 FOR EACH ROW EXECUTE FUNCTION take_over_cluster();",
            )
            .await
            .unwrap();

        let error = manager
            .drive_claimed_cluster(service, claim)
            .await
            .expect_err("the Start was taken over");
        assert!(
            matches!(
                &error,
                ExternalServiceError::ClusterClaimTakenOver { service_id: id, done, .. }
                    if *id == service_id && done == &monitor
            ),
            "{error:?}"
        );
        assert!(is_running(&containers, &monitor).await);
        assert!(!is_running(&containers, &primary).await);
        let service = manager.get_service(service_id).await.unwrap();
        assert_eq!(service.status, "starting", "left to the new holder");
        assert_ne!(service.claim_token, Some(claim.token()));
        manager.stop_role_reconciler(service_id).await;
    }

    /// CodeRabbit on #2293: a refresh that failed (the database write, not
    /// a takeover) was only logged, and the Start went on to its next
    /// member without knowing whether it still held the cluster. It stops.
    #[tokio::test]
    async fn a_start_that_cannot_confirm_its_claim_stops() {
        use sea_orm::ConnectionTrait;
        let (manager, _test_db) = setup_test_manager_or_skip!();
        let mut containers = containers_for(&manager);
        let name = unique("unconfirmed");
        let (service_id, monitor, primary) =
            two_stopped_members(&manager, &mut containers, &name).await;
        let (service, claim) = manager
            .claim_cluster(service_id, ClusterLifecycleAction::Start, false)
            .await
            .unwrap();
        // This test's schema refuses every heartbeat from now on.
        manager
            .db
            .execute_unprepared(
                "CREATE FUNCTION refuse_heartbeat() RETURNS trigger AS $$ \
                 BEGIN IF NEW.claim_heartbeat_at IS DISTINCT FROM OLD.claim_heartbeat_at THEN \
                 RAISE EXCEPTION 'test: refusing a claim heartbeat'; \
                 END IF; RETURN NEW; END $$ LANGUAGE plpgsql; \
                 CREATE TRIGGER refuse_heartbeat BEFORE UPDATE ON external_services \
                 FOR EACH ROW EXECUTE FUNCTION refuse_heartbeat();",
            )
            .await
            .unwrap();

        let error = manager
            .drive_claimed_cluster(service, claim)
            .await
            .expect_err("the Start cannot confirm its claim");
        assert!(
            matches!(
                &error,
                ExternalServiceError::ClusterClaimUnconfirmed { service_id: id, done, reason, .. }
                    if *id == service_id && done == "none" && reason.contains("refusing")
            ),
            "{error:?}"
        );
        assert!(!is_running(&containers, &monitor).await);
        assert!(!is_running(&containers, &primary).await);
        // Greptile on #2293: the claim is not released to the previous
        // status as if nothing had changed; it is left for stale recovery.
        let service = manager.get_service(service_id).await.unwrap();
        assert_eq!(service.status, "starting");
        assert_eq!(service.claim_token, Some(claim.token()));
    }

    /// CodeRabbit on #2293: a Start taken over after its last member had its
    /// release match nothing, yet reported success. It reports the
    /// takeover, and the new holder's claim stays.
    #[tokio::test]
    async fn a_start_whose_release_finds_the_claim_gone_reports_the_takeover() {
        let (manager, _test_db) = setup_test_manager_or_skip!();
        // No members: the Start reaches its release with nothing to act on.
        let name = unique("lastmember");
        let service_id = insert_cluster_at_auth_version(&manager, &name, None, &[]).await;
        hold_cluster(&manager, service_id, "stopped", chrono::Duration::zero()).await;
        let (service, claim) = manager
            .claim_cluster(service_id, ClusterLifecycleAction::Start, false)
            .await
            .unwrap();
        let new_token = take_claim_over(&manager, service_id).await;

        let error = manager
            .drive_claimed_cluster(service, claim)
            .await
            .expect_err("the Start's release found the claim taken over");
        assert!(
            matches!(
                &error,
                ExternalServiceError::ClusterClaimTakenOver { service_id: id, .. }
                    if *id == service_id
            ),
            "{error:?}"
        );
        let service = manager.get_service(service_id).await.unwrap();
        assert_eq!(service.status, "starting");
        assert_eq!(service.claim_token, Some(new_token));
    }

    /// CodeRabbit on #2293: removing a member was admitted once a claim's
    /// heartbeat was stale, but its holder may only have stalled, with the
    /// member in a list it read before. Admitting the removal replaces the
    /// token, so that holder's next refresh finds the claim gone.
    #[tokio::test]
    async fn removing_a_member_fences_a_stale_claim() {
        let (manager, _test_db) = setup_test_manager_or_skip!();
        let name = unique("removefence");
        // Three data members, so removing one keeps quorum.
        let service_id = insert_cluster_at_auth_version(
            &manager,
            &name,
            None,
            &[
                ("monitor", "running"),
                ("replica", "stopped"),
                ("replica", "stopped"),
                ("replica", "stopped"),
            ],
        )
        .await;
        let (_, stalled) = manager
            .claim_cluster(service_id, ClusterLifecycleAction::Start, false)
            .await
            .unwrap();
        hold_cluster(
            &manager,
            service_id,
            "starting",
            CLUSTER_CLAIM_STALE_AFTER + chrono::Duration::minutes(1),
        )
        .await;
        let replica = service_members::Entity::find()
            .filter(service_members::Column::ServiceId.eq(service_id))
            .filter(service_members::Column::Role.eq("replica"))
            .one(manager.db.as_ref())
            .await
            .unwrap()
            .expect("the replica");

        manager
            .hold_member_for_removal(service_id, &replica, &RemovalQuorum::replaced_by(None))
            .await
            .unwrap();
        assert!(!manager.refresh_cluster_claim(&stalled).await.unwrap());
        let service = manager.get_service(service_id).await.unwrap();
        assert_eq!(service.status, "starting", "stale recovery still sees it");
        assert_ne!(service.claim_token, Some(stalled.token()));
    }

    /// Greptile on #2293: a cluster Stop skipped a worker member whose
    /// container already read stopped, so the worker's agent never saw that
    /// Stop and could not refuse a start issued before it and arriving
    /// later. The stop is always sent, with the time it was issued.
    #[tokio::test]
    async fn a_stop_is_sent_to_a_worker_even_when_its_container_reads_stopped() {
        use axum::extract::{Path as AxPath, Query as AxQuery, State as AxState};
        use axum::routing::{get, post};
        type Seen = std::sync::Arc<std::sync::Mutex<Vec<(String, Option<i64>)>>>;
        #[derive(serde::Deserialize)]
        struct Order {
            issued_at_ms: Option<i64>,
        }
        async fn status(AxPath(name): AxPath<String>) -> axum::Json<serde_json::Value> {
            axum::Json(serde_json::json!({
                "success": true,
                "data": {
                    "container_name": name,
                    "container_id": "abc123",
                    "running": false,
                    "health": null,
                    "state": "exited"
                },
                "error": null
            }))
        }
        async fn lifecycle(
            AxState(seen): AxState<Seen>,
            AxPath((name, verb)): AxPath<(String, String)>,
            AxQuery(order): AxQuery<Order>,
        ) -> axum::Json<serde_json::Value> {
            seen.lock()
                .unwrap()
                .push((format!("{name}/{verb}"), order.issued_at_ms));
            axum::Json(serde_json::json!({"success": true, "data": "stopped", "error": null}))
        }

        let (manager, _test_db) = setup_test_manager_or_skip!();
        let seen: Seen = Default::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = axum::Router::new()
            .route("/agent/services/{name}/status", get(status))
            .route("/agent/services/{name}/{verb}", post(lifecycle))
            .with_state(seen.clone());
        let agent = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let node_id = 4242;
        let mut node = crate::services::test_support::nodes_test_model(node_id);
        node.address = format!("http://{address}");
        node.token_encrypted = Some(
            manager
                .encryption_service
                .encrypt_string("node-token")
                .unwrap(),
        );
        let node: temps_entities::nodes::ActiveModel = node.into();
        temps_entities::nodes::Entity::insert(node)
            .exec(manager.db.as_ref())
            .await
            .unwrap();
        let name = unique("workerstop");
        let service_id =
            insert_cluster_at_auth_version(&manager, &name, None, &[("primary", "running")]).await;
        let mut member = only_member(&manager, service_id).await;
        let mut on_worker: service_members::ActiveModel = member.clone().into();
        on_worker.node_id = Set(Some(node_id));
        on_worker.update(manager.db.as_ref()).await.unwrap();
        member.node_id = Some(node_id);

        let before = Utc::now().timestamp_millis();
        let outcome = manager
            .set_cluster_member_running(&member, ClusterLifecycleAction::Stop)
            .await;
        agent.abort();

        assert_eq!(outcome, Ok(()));
        let seen = seen.lock().unwrap().clone();
        assert!(
            matches!(
                &seen[..],
                [(path, Some(issued))] if path == &format!("{}/stop", member.container_name)
                    && *issued >= before
            ),
            "{seen:?}"
        );
    }

    /// CodeRabbit on #2267: the claim was fenced on `updated_at`, which a
    /// health result also stamps. A health write that took its timestamp
    /// before a takeover and landed after it put back an `updated_at` the
    /// old holder's fence still accepted, so its release ended the new
    /// holder's claim. The token is written by claims alone.
    #[tokio::test]
    async fn a_late_health_write_never_lets_a_taken_over_claim_release() {
        let (manager, _test_db) = setup_test_manager_or_skip!();
        let name = unique("latewrite");
        let service_id =
            insert_cluster_at_auth_version(&manager, &name, None, &[("monitor", "running")]).await;
        let first = manager
            .claim_running_cluster_for_member_restart(service_id)
            .await
            .unwrap()
            .expect("a running cluster is claimed");
        let new_token = take_claim_over(&manager, service_id).await;
        // The delayed health write lands now, carrying a timestamp from
        // before the takeover.
        external_services::Entity::update_many()
            .col_expr(
                external_services::Column::HealthStatus,
                sea_orm::sea_query::Expr::value(Some("operational".to_string())),
            )
            .col_expr(
                external_services::Column::UpdatedAt,
                sea_orm::sea_query::Expr::value(Utc::now() - chrono::Duration::minutes(20)),
            )
            .filter(external_services::Column::Id.eq(service_id))
            .exec(manager.db.as_ref())
            .await
            .unwrap();

        assert!(!manager.release_member_restart_claim(&first).await.unwrap());
        let service = manager.get_service(service_id).await.unwrap();
        assert_eq!(service.status, MEMBER_RESTART_CLAIM_STATUS);
        assert_eq!(service.claim_token, Some(new_token));
        manager.stop_role_reconciler(service_id).await;
    }

    /// CodeRabbit on #2267: an abandoned claim was aged by `updated_at`, so
    /// a settings save on the cluster kept it from going stale. It is aged
    /// by its own heartbeat, which only its holder writes.
    #[tokio::test]
    async fn a_settings_save_does_not_keep_an_abandoned_claim_alive() {
        let (manager, _test_db) = setup_test_manager_or_skip!();
        let name = unique("abandoned");
        let service_id =
            insert_cluster_at_auth_version(&manager, &name, None, &[("monitor", "running")]).await;
        manager
            .claim_running_cluster_for_member_restart(service_id)
            .await
            .unwrap()
            .expect("a running cluster is claimed");
        // Its holder died a stale window ago.
        external_services::Entity::update_many()
            .col_expr(
                external_services::Column::ClaimHeartbeatAt,
                sea_orm::sea_query::Expr::value(Some(
                    Utc::now() - (CLUSTER_CLAIM_STALE_AFTER + chrono::Duration::minutes(1)),
                )),
            )
            .filter(external_services::Column::Id.eq(service_id))
            .exec(manager.db.as_ref())
            .await
            .unwrap();
        // An operator saves a setting (the model save stamps `updated_at`).
        external_services::ActiveModel {
            id: Set(service_id),
            metrics_enabled: Set(false),
            ..Default::default()
        }
        .update(manager.db.as_ref())
        .await
        .unwrap();

        let service = manager.get_service(service_id).await.unwrap();
        assert!(Utc::now() - service.updated_at < chrono::Duration::minutes(1));
        assert_eq!(
            manager.recover_abandoned_cluster_claim(&service).await,
            Some(AbandonedClaim::MemberRestart)
        );
        let service = manager.get_service(service_id).await.unwrap();
        assert_eq!(service.status, "running");
        assert_eq!(service.claim_token, None);
        assert_eq!(service.claim_heartbeat_at, None);
        manager.stop_role_reconciler(service_id).await;
    }

    /// A claim left by a binary older than the token column has no token
    /// and no heartbeat: it is aged by `updated_at` and recovered as before.
    #[tokio::test]
    async fn a_claim_from_before_the_token_column_is_still_recovered() {
        let (manager, _test_db) = setup_test_manager_or_skip!();
        let name = unique("legacy");
        let service_id =
            insert_cluster_at_auth_version(&manager, &name, None, &[("monitor", "running")]).await;
        let stale = hold_cluster(
            &manager,
            service_id,
            MEMBER_RESTART_CLAIM_STATUS,
            CLUSTER_CLAIM_STALE_AFTER + chrono::Duration::minutes(1),
        )
        .await;
        assert_eq!(stale.claim_token, None);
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

    /// CodeRabbit on #2267: two checks of one cluster (periodic and on
    /// demand) both found a member due; the second, claiming once the
    /// first released, started it again at once. The backoff is checked
    /// again under the claim.
    #[tokio::test]
    async fn a_member_another_watch_just_tried_waits_for_its_backoff() {
        let (manager, _test_db) = setup_test_manager_or_skip!();
        let mut containers = containers_for(&manager);
        let name = unique("regate");
        let service_id =
            insert_cluster_at_auth_version(&manager, &name, None, &[("monitor", "exited")]).await;
        let container = format!("postgres-{name}-0");
        exited_container(&mut containers, &container).await;
        let service = manager.get_service(service_id).await.unwrap();
        let member = only_member(&manager, service_id).await;

        let backoff = MemberRestartBackoff::default();
        assert_eq!(
            backoff.gate(member.id, Instant::now()),
            RestartGate::Attempt { attempt: 1 }
        );
        // The other check tried it after this one read the gate.
        backoff.record_attempt(member.id, Instant::now());

        let mut claim = manager
            .claim_running_cluster_for_member_restart(service_id)
            .await
            .unwrap()
            .expect("claim");
        let outcome = manager
            .restart_member_under_claim(&service, &member, "exited", &mut claim, &backoff)
            .await;
        assert!(
            matches!(outcome, Ok(MemberRestartOutcome::Waiting { .. })),
            "{outcome:?}"
        );
        assert!(!is_running(&containers, &container).await);
        assert!(manager.release_member_restart_claim(&claim).await.unwrap());
    }

    /// Greptile and CodeRabbit on #2267: an interrupted Start found stale,
    /// then stopped by an operator before recovery claimed it, was started
    /// again by the recovery. The Stop stands.
    #[tokio::test]
    async fn recovering_an_interrupted_start_never_undoes_a_later_stop() {
        let (manager, _test_db) = setup_test_manager_or_skip!();
        let mut containers = containers_for(&manager);
        let name = unique("superseded");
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
        // The operator's Stop finishes after the stale claim was read.
        hold_cluster(&manager, service_id, "stopped", chrono::Duration::zero()).await;

        assert_eq!(manager.recover_abandoned_cluster_claim(&stale).await, None);
        assert!(!is_running(&containers, &container).await);
        assert_eq!(member_status(&manager, service_id).await, "stopped");
        assert_eq!(
            manager.get_service(service_id).await.unwrap().status,
            "stopped"
        );
    }

    /// CodeRabbit on #2267: a recovered Start that could not start a member
    /// (its node's agent was unreachable, say) returned the cluster to
    /// `running` with that member `stopped`, which nothing retried. It is
    /// recorded `exited`, so the watch keeps starting it with backoff.
    #[tokio::test]
    async fn a_member_an_interrupted_start_could_not_start_is_retried() {
        let (manager, _test_db) = setup_test_manager_or_skip!();
        let name = unique("unstarted");
        // No container: its start fails.
        let service_id =
            insert_cluster_at_auth_version(&manager, &name, None, &[("monitor", "stopped")]).await;
        let stale = hold_cluster(
            &manager,
            service_id,
            "starting",
            CLUSTER_CLAIM_STALE_AFTER + chrono::Duration::minutes(1),
        )
        .await;

        assert_eq!(manager.recover_abandoned_cluster_claim(&stale).await, None);
        let service = manager.get_service(service_id).await.unwrap();
        assert_eq!(service.status, "running");
        assert!(
            service.error_message.is_some(),
            "the failed Start is recorded"
        );
        assert_eq!(
            member_status(&manager, service_id).await,
            MEMBER_EXITED_STATUS
        );

        let backoff = MemberRestartBackoff::default();
        let report = manager.watch_cluster_members(&service, &backoff).await;
        assert!(
            matches!(
                report.down[..],
                [DownMember {
                    outcome: MemberRestartOutcome::Failed { attempt: 1, .. },
                    ..
                }]
            ),
            "{report:?}"
        );
    }

    /// This test's schema refuses to record any member `exited`.
    async fn refuse_exited_members(manager: &ExternalServiceManager) {
        use sea_orm::ConnectionTrait;
        manager
            .db
            .execute_unprepared(
                "CREATE FUNCTION refuse_exited_member() RETURNS trigger AS $$ \
                 BEGIN IF NEW.status = 'exited' THEN \
                 RAISE EXCEPTION 'test: refusing to record an exited member'; \
                 END IF; RETURN NEW; END $$ LANGUAGE plpgsql; \
                 CREATE TRIGGER refuse_exited_member BEFORE UPDATE ON service_members \
                 FOR EACH ROW EXECUTE FUNCTION refuse_exited_member();",
            )
            .await
            .unwrap();
    }

    /// CodeRabbit on #2267: a Start that could not record its unstarted
    /// members `exited` still released the cluster `running`, leaving them
    /// `stopped`, which nothing retries. The claim is kept instead, so the
    /// Start is finished once it is stale.
    #[tokio::test]
    async fn a_start_that_cannot_hand_members_to_the_watch_stays_unfinished() {
        let (manager, _test_db) = setup_test_manager_or_skip!();
        let name = unique("nohandoff");
        // No container: its start fails.
        let service_id =
            insert_cluster_at_auth_version(&manager, &name, None, &[("monitor", "stopped")]).await;
        let stale = hold_cluster(
            &manager,
            service_id,
            "starting",
            CLUSTER_CLAIM_STALE_AFTER + chrono::Duration::minutes(1),
        )
        .await;
        refuse_exited_members(&manager).await;

        assert_eq!(manager.recover_abandoned_cluster_claim(&stale).await, None);
        assert_eq!(
            manager.get_service(service_id).await.unwrap().status,
            "starting",
            "the Start is left for stale recovery to finish"
        );
        assert_eq!(member_status(&manager, service_id).await, "stopped");
        manager.stop_role_reconciler(service_id).await;
    }

    /// CodeRabbit on #2267: a member found down whose `exited` could not be
    /// recorded was dropped from the report, so the outage went unreported
    /// that cycle. It is reported, and not started.
    #[tokio::test]
    async fn a_down_member_that_cannot_be_recorded_is_still_reported() {
        let (manager, _test_db) = setup_test_manager_or_skip!();
        let mut containers = containers_for(&manager);
        let name = unique("unrecorded");
        let service_id =
            insert_cluster_at_auth_version(&manager, &name, None, &[("monitor", "running")]).await;
        let container = format!("postgres-{name}-0");
        exited_container(&mut containers, &container).await;
        refuse_exited_members(&manager).await;

        let backoff = MemberRestartBackoff::default();
        let service = manager.get_service(service_id).await.unwrap();
        let report = manager.watch_cluster_members(&service, &backoff).await;

        assert!(
            matches!(
                &report.down[..],
                [DownMember { outcome: MemberRestartOutcome::Skipped { reason }, .. }]
                    if reason.contains("could not be recorded")
            ),
            "{report:?}"
        );
        assert!(!is_running(&containers, &container).await);
        assert_eq!(member_status(&manager, service_id).await, "running");
    }

    /// CodeRabbit on #2267: resetting a cluster's health verdict stamped
    /// `updated_at`, extending the age a `starting` claim is judged
    /// abandoned by. The reset leaves it alone.
    #[tokio::test]
    async fn clearing_the_health_verdict_keeps_updated_at() {
        let (manager, _test_db) = setup_test_manager_or_skip!();
        let name = unique("verdict");
        let service_id =
            insert_cluster_at_auth_version(&manager, &name, None, &[("monitor", "stopped")]).await;
        let stale = hold_cluster(
            &manager,
            service_id,
            "starting",
            CLUSTER_CLAIM_STALE_AFTER + chrono::Duration::minutes(1),
        )
        .await;
        external_services::Entity::update_many()
            .col_expr(
                external_services::Column::HealthStatus,
                sea_orm::sea_query::Expr::value("down"),
            )
            .col_expr(
                external_services::Column::ConsecutiveHealthFailures,
                sea_orm::sea_query::Expr::value(3),
            )
            .filter(external_services::Column::Id.eq(service_id))
            .exec(manager.db.as_ref())
            .await
            .unwrap();

        crate::health_monitor::write_cleared_health_verdict(manager.db.as_ref(), service_id)
            .await
            .unwrap();
        let service = manager.get_service(service_id).await.unwrap();
        assert_eq!(service.health_status, None);
        assert_eq!(service.consecutive_health_failures, 0);
        assert_eq!(service.updated_at, stale.updated_at);
    }

    /// CodeRabbit on #2267: removing a replica did not honour the restart
    /// claim, so a watch that had read the member could start its surviving
    /// container after the removal. Removal is refused while a member
    /// restart holds the cluster, and a member being removed is never
    /// started.
    #[tokio::test]
    async fn a_member_being_removed_is_never_started() {
        let (manager, _test_db) = setup_test_manager_or_skip!();
        let mut containers = containers_for(&manager);
        let name = unique("removing");
        // Two more data members, so removing one keeps quorum.
        let service_id = insert_cluster_at_auth_version(
            &manager,
            &name,
            None,
            &[
                ("replica", "exited"),
                ("replica", "stopped"),
                ("replica", "stopped"),
            ],
        )
        .await;
        let container = format!("postgres-{name}-0");
        exited_container(&mut containers, &container).await;
        let service = manager.get_service(service_id).await.unwrap();
        let member = member_at(&manager, service_id, 0).await;

        let claim = manager
            .claim_running_cluster_for_member_restart(service_id)
            .await
            .unwrap()
            .expect("claim");
        let refused = manager
            .hold_member_for_removal(service_id, &member, &RemovalQuorum::replaced_by(None))
            .await;
        assert!(
            matches!(
                refused,
                Err(ExternalServiceError::ClusterBusy { service_id: id, .. }) if id == service_id
            ),
            "{refused:?}"
        );
        assert_eq!(
            member_at(&manager, service_id, 0).await.status,
            MEMBER_EXITED_STATUS
        );
        assert!(manager.release_member_restart_claim(&claim).await.unwrap());

        manager
            .hold_member_for_removal(service_id, &member, &RemovalQuorum::replaced_by(None))
            .await
            .expect("removal may begin on a running cluster");
        let mut claim = manager
            .claim_running_cluster_for_member_restart(service_id)
            .await
            .unwrap()
            .expect("claim");
        let backoff = MemberRestartBackoff::default();
        let outcome = manager
            .restart_member_under_claim(&service, &member, "exited", &mut claim, &backoff)
            .await;
        assert!(
            matches!(
                &outcome,
                Ok(MemberRestartOutcome::Skipped { reason })
                    if *reason == format!("the member is now '{MEMBER_REMOVING_STATUS}'")
            ),
            "{outcome:?}"
        );
        assert!(!is_running(&containers, &container).await);
        assert!(manager.release_member_restart_claim(&claim).await.unwrap());
    }

    /// CodeRabbit on #2267: the watch records a member whose container is
    /// missing as `exited`, and a Stop then halted on it ("does not
    /// exist"), leaving every later member running. A missing container
    /// of an `exited` member has nothing to stop; one of a `running` member
    /// still fails the Stop, and its row stays as it was.
    #[tokio::test]
    async fn stop_passes_an_exited_member_whose_container_is_missing() {
        let (manager, _test_db) = setup_test_manager_or_skip!();
        let name = unique("gone");
        let service_id =
            insert_cluster_at_auth_version(&manager, &name, None, &[("monitor", "exited")]).await;
        manager
            .run_cluster_lifecycle(service_id, ClusterLifecycleAction::Stop)
            .await
            .expect("an exited member without a container is stopped");
        assert_eq!(member_status(&manager, service_id).await, "stopped");
        assert_eq!(
            manager.get_service(service_id).await.unwrap().status,
            "stopped"
        );

        let name = unique("lost");
        let service_id =
            insert_cluster_at_auth_version(&manager, &name, None, &[("monitor", "running")]).await;
        let error = manager
            .run_cluster_lifecycle(service_id, ClusterLifecycleAction::Stop)
            .await
            .expect_err("a running member's missing container fails the Stop");
        assert!(error.to_string().contains("does not exist"), "{error}");
        assert_eq!(member_status(&manager, service_id).await, "running");
        assert_eq!(
            manager.get_service(service_id).await.unwrap().status,
            "running"
        );
    }

    /// CodeRabbit on #2267: a Stop that stopped a container and then could
    /// not record it left the row `running`, and the watch started the
    /// container again as one that had exited on its own. The member is
    /// recorded stopped first: here that write fails, so its container is
    /// never stopped.
    #[tokio::test]
    async fn a_stop_that_cannot_record_a_member_does_not_stop_it() {
        use sea_orm::ConnectionTrait;
        let (manager, _test_db) = setup_test_manager_or_skip!();
        let mut containers = containers_for(&manager);
        let name = unique("intent");
        let service_id =
            insert_cluster_at_auth_version(&manager, &name, None, &[("monitor", "running")]).await;
        let container = format!("postgres-{name}-0");
        exited_container(&mut containers, &container).await;
        containers
            .docker
            .start_container(
                &container,
                None::<bollard::query_parameters::StartContainerOptions>,
            )
            .await
            .expect("start the member container");
        assert!(is_running(&containers, &container).await);
        // This test's schema refuses to record any member stopped.
        manager
            .db
            .execute_unprepared(
                "CREATE FUNCTION refuse_stopped_member() RETURNS trigger AS $$ \
                 BEGIN IF NEW.status = 'stopped' THEN \
                 RAISE EXCEPTION 'test: refusing to record a stopped member'; \
                 END IF; RETURN NEW; END $$ LANGUAGE plpgsql; \
                 CREATE TRIGGER refuse_stopped_member BEFORE UPDATE ON service_members \
                 FOR EACH ROW EXECUTE FUNCTION refuse_stopped_member();",
            )
            .await
            .unwrap();

        let error = manager
            .run_cluster_lifecycle(service_id, ClusterLifecycleAction::Stop)
            .await
            .expect_err("the member could not be recorded stopped");
        assert!(error.to_string().contains("before stopping it"), "{error}");
        assert!(
            is_running(&containers, &container).await,
            "a member that could not be recorded stopped keeps running"
        );
        assert_eq!(member_status(&manager, service_id).await, "running");
        assert_eq!(
            manager.get_service(service_id).await.unwrap().status,
            "running"
        );
    }

    /// Greptile on #2267: the claim was fenced on the row's `updated_at`,
    /// which a health result or settings save also stamps, so such a write
    /// made the restart lose its own claim and leave the cluster
    /// `restarting` for the stale window. The claim survives them.
    #[tokio::test]
    async fn unrelated_writes_to_the_cluster_keep_the_member_restart_claim() {
        let (manager, _test_db) = setup_test_manager_or_skip!();
        let name = unique("unrelated");
        let service_id =
            insert_cluster_at_auth_version(&manager, &name, None, &[("monitor", "exited")]).await;
        let mut claim = manager
            .claim_running_cluster_for_member_restart(service_id)
            .await
            .unwrap()
            .expect("claim");
        // A health check saves its result (the model save stamps `updated_at`).
        external_services::ActiveModel {
            id: Set(service_id),
            health_status: Set(Some("degraded".to_string())),
            ..Default::default()
        }
        .update(manager.db.as_ref())
        .await
        .unwrap();

        assert!(manager
            .refresh_member_restart_claim(&mut claim)
            .await
            .unwrap());
        assert!(manager.release_member_restart_claim(&claim).await.unwrap());
        assert_eq!(
            manager.get_service(service_id).await.unwrap().status,
            "running"
        );
    }

    /// Greptile on #2267: a member left `removing` by an interrupted removal
    /// made every later cluster Stop and Start fail as "still being
    /// provisioned". Stop stops what is left of it and Start skips it; its
    /// row keeps saying `removing` until it is removed again.
    #[tokio::test]
    async fn an_interrupted_removal_never_blocks_stop_or_start() {
        let (manager, _test_db) = setup_test_manager_or_skip!();
        let name = unique("half-removed");
        // Its container is already gone.
        let service_id = insert_cluster_at_auth_version(
            &manager,
            &name,
            None,
            &[("replica", MEMBER_REMOVING_STATUS)],
        )
        .await;
        for action in [ClusterLifecycleAction::Stop, ClusterLifecycleAction::Start] {
            manager
                .run_cluster_lifecycle(service_id, action)
                .await
                .unwrap_or_else(|error| panic!("{action:?}: {error}"));
            assert_eq!(
                member_status(&manager, service_id).await,
                MEMBER_REMOVING_STATUS,
                "{action:?}"
            );
        }
        manager.stop_role_reconciler(service_id).await;
    }

    /// Greptile on #2267: a check that found the member in a state Docker is
    /// changing (or could not read it) kept its stable window open, so a
    /// running check, ten minutes of such checks and another running check
    /// forgot every attempt of a member that kept crashing. Such a check
    /// leaves the row alone but restarts the window.
    #[tokio::test]
    async fn an_unconfirmed_check_restarts_the_stable_window() {
        let (manager, _test_db) = setup_test_manager_or_skip!();
        let mut containers = containers_for(&manager);
        let name = unique("paused");
        let service_id =
            insert_cluster_at_auth_version(&manager, &name, None, &[("monitor", "running")]).await;
        let container = format!("postgres-{name}-0");
        exited_container(&mut containers, &container).await;
        containers
            .docker
            .start_container(
                &container,
                None::<bollard::query_parameters::StartContainerOptions>,
            )
            .await
            .expect("start the member container");
        containers
            .docker
            .pause_container(&container)
            .await
            .expect("pause the member container");
        let member = only_member(&manager, service_id).await;

        let backoff = MemberRestartBackoff::default();
        let now = Instant::now();
        let ago = |minutes: u64| {
            now.checked_sub(Duration::from_secs(minutes * 60))
                .expect("the clock is past it")
        };
        backoff.record_attempt(member.id, ago(20));
        // Seen running nine minutes ago: one minute short of stable.
        backoff.observed_running(member.id, ago(9));

        let service = manager.get_service(service_id).await.unwrap();
        let report = manager.watch_cluster_members(&service, &backoff).await;
        assert_eq!(report, ClusterMemberWatchReport::default());
        assert_eq!(member_status(&manager, service_id).await, "running");

        // Running again two minutes later: without the paused check in
        // between it would count as eleven minutes up and be forgotten.
        backoff.observed_running(member.id, now + Duration::from_secs(120));
        assert_eq!(backoff.len(), 1);
        assert_eq!(
            backoff.gate(member.id, now + Duration::from_secs(120)),
            RestartGate::Attempt { attempt: 2 }
        );
    }
}
