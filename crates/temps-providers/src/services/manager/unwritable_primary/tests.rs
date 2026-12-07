// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use crate::services::test_support::{
    cluster_member_health, encrypted_service_model, health_report,
};

/// The F-ha-20 report: the primary's PostgreSQL fails the monitor's check
/// while its keeper reported 4s ago; the standby is in sync.
fn stuck_primary_report() -> ClusterHealthReport {
    let mut primary = cluster_member_health("app-ha-1", "primary");
    primary.health = 0;
    primary.seconds_since_report = 4;
    health_report(vec![
        primary,
        cluster_member_health("app-ha-2", "secondary"),
    ])
}

fn formation() -> FormationState {
    FormationState::of(&stuck_primary_report())
}

fn fail_over() -> UnwritablePrimaryVerdict {
    UnwritablePrimaryVerdict::FailOver {
        primary: "app-ha-1".to_string(),
        standby: "app-ha-2".to_string(),
    }
}

#[test]
fn a_reporting_primary_that_fails_its_check_is_failed_over_to_the_in_sync_standby() {
    assert_eq!(
        unwritable_primary_verdict(&stuck_primary_report()),
        fail_over()
    );
}

/// Only a primary that takes no writes is acted on: a healthy one, one not
/// checked yet, and a monitor that could not be read are left alone.
#[test]
fn a_writable_or_unknown_primary_is_left_alone() {
    let healthy = health_report(vec![
        cluster_member_health("app-ha-1", "primary"),
        cluster_member_health("app-ha-2", "secondary"),
    ]);
    assert_eq!(
        unwritable_primary_verdict(&healthy),
        UnwritablePrimaryVerdict::Writable
    );

    let mut unchecked = stuck_primary_report();
    unchecked.members[0].health = -1;
    assert_eq!(
        unwritable_primary_verdict(&unchecked),
        UnwritablePrimaryVerdict::Writable
    );

    let mut unread = stuck_primary_report();
    unread.monitor_error = Some("connection refused".to_string());
    assert_eq!(
        unwritable_primary_verdict(&unread),
        UnwritablePrimaryVerdict::Writable
    );
}

/// A silent keeper is pg_auto_failover's own case.
#[test]
fn a_silent_primary_is_left_to_the_monitor() {
    let mut report = stuck_primary_report();
    report.members[0].seconds_since_report = 45;
    let verdict = unwritable_primary_verdict(&report);
    assert!(
        matches!(&verdict, UnwritablePrimaryVerdict::Hold { reason, .. }
            if reason.contains("fails over on its own")),
        "{verdict:?}"
    );
}

/// No failover that could lose committed writes or race the monitor: the
/// standby must be a healthy, reporting, promotable secondary in the
/// replication quorum, and no member may be in a transition.
#[test]
fn no_failover_without_a_safe_standby_or_during_a_transition() {
    type Change = fn(&mut ClusterHealthReport);
    let unsafe_cases: [(&str, Change); 7] = [
        ("standby failing its check", |r| r.members[1].health = 0),
        ("standby not checked yet", |r| r.members[1].health = -1),
        ("standby silent", |r| r.members[1].seconds_since_report = 40),
        ("standby never promoted", |r| {
            r.members[1].candidate_priority = 0
        }),
        ("standby asynchronous", |r| {
            r.members[1].replication_quorum = false
        }),
        ("standby catching up", |r| {
            r.members[1].reported_state = "catchingup".to_string();
            r.members[1].goal_state = "catchingup".to_string();
        }),
        ("a transition in flight", |r| {
            r.members[1].goal_state = "prepare_promotion".to_string()
        }),
    ];
    for (case, change) in unsafe_cases {
        let mut report = stuck_primary_report();
        change(&mut report);
        assert!(
            matches!(
                unwritable_primary_verdict(&report),
                UnwritablePrimaryVerdict::Hold { .. }
            ),
            "{case}: {:?}",
            unwritable_primary_verdict(&report)
        );
    }
}

/// Two members in a writable state, neither serving: which one the
/// monitor means is not plain, so nothing is asked.
#[test]
fn an_ambiguous_primary_is_not_failed_over() {
    let mut report = stuck_primary_report();
    let mut other = cluster_member_health("app-ha-3", "wait_primary");
    other.health = 0;
    report.members.push(other);
    let verdict = unwritable_primary_verdict(&report);
    assert!(
        matches!(&verdict, UnwritablePrimaryVerdict::Hold { reason, .. }
            if reason.contains("more than one")),
        "{verdict:?}"
    );
}

#[test]
fn the_standby_the_monitor_prefers_is_chosen() {
    let mut report = stuck_primary_report();
    let mut preferred = cluster_member_health("app-ha-3", "secondary");
    preferred.candidate_priority = 150;
    report.members.push(preferred);
    assert_eq!(
        unwritable_primary_verdict(&report),
        UnwritablePrimaryVerdict::FailOver {
            primary: "app-ha-1".to_string(),
            standby: "app-ha-3".to_string(),
        }
    );
}

/// Temps asks once the primary has taken no writes for the bound, then at
/// most once per retry period, and starts over when the cluster writes
/// again or another member is the stuck primary.
#[test]
fn a_failover_is_asked_once_the_primary_stays_unwritable() {
    let episodes = UnwritablePrimaryEpisodes::default();
    let t0 = Instant::now();
    let at = |secs: u64| t0 + Duration::from_secs(secs);

    assert!(!episodes.should_ask(7, &fail_over(), &formation(), t0));
    assert!(!episodes.should_ask(7, &fail_over(), &formation(), at(30)));
    assert!(episodes.should_ask(7, &fail_over(), &formation(), at(60)));
    assert_eq!(
        episodes.unwritable_for(7, at(60)),
        Some(Duration::from_secs(60))
    );
    assert!(!episodes.should_ask(7, &fail_over(), &formation(), at(90)));
    assert!(!episodes.should_ask(7, &fail_over(), &formation(), at(60 + 299)));
    assert!(episodes.should_ask(7, &fail_over(), &formation(), at(60 + 300)));

    // Writing again ends the episode.
    assert!(!episodes.should_ask(
        7,
        &UnwritablePrimaryVerdict::Writable,
        &formation(),
        at(400)
    ));
    assert!(episodes.is_empty());
    assert!(!episodes.should_ask(7, &fail_over(), &formation(), at(401)));
    assert!(episodes.should_ask(7, &fail_over(), &formation(), at(461)));

    // Another stuck primary is another episode.
    let other = UnwritablePrimaryVerdict::FailOver {
        primary: "app-ha-2".to_string(),
        standby: "app-ha-1".to_string(),
    };
    assert!(!episodes.should_ask(7, &other, &formation(), at(462)));
    assert!(episodes.should_ask(7, &other, &formation(), at(522)));
}

/// A hold is not asked on, but the time counts: once a standby is ready,
/// a primary unwritable long enough is failed over at once.
#[test]
fn time_on_hold_counts_towards_the_bound() {
    let episodes = UnwritablePrimaryEpisodes::default();
    let t0 = Instant::now();
    let hold = UnwritablePrimaryVerdict::Hold {
        primary: "app-ha-1".to_string(),
        reason: "the monitor is already moving app-ha-2".to_string(),
    };
    assert!(!episodes.should_ask(7, &hold, &formation(), t0));
    assert!(!episodes.should_ask(7, &hold, &formation(), t0 + Duration::from_secs(90)));
    assert!(episodes.should_ask(7, &fail_over(), &formation(), t0 + Duration::from_secs(95)));

    episodes.should_ask(8, &hold, &formation(), t0);
    episodes.retain(&HashSet::from([8]));
    assert_eq!(episodes.len(), 1);
    episodes.clear(8);
    assert!(episodes.is_empty());
}

#[test]
fn the_standby_is_found_under_its_container_or_legacy_name() {
    let member = |id: i32, role: &str, name: &str, ordinal: i32| service_members::Model {
        id,
        service_id: 7,
        node_id: None,
        role: role.to_string(),
        container_id: None,
        container_name: name.to_string(),
        hostname: None,
        port: None,
        compute_ip: None,
        status: "running".to_string(),
        ordinal,
        config: None,
        provisioning_step: None,
        provisioning_error: None,
        monitor_dropped_at: None,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    };
    let members = vec![
        member(1, "monitor", "app-ha-0", 0),
        member(2, "primary", "app-ha-1", 1),
        member(3, "replica", "app-ha-2", 2),
    ];
    assert_eq!(
        data_member_listed_as(&members, "app-ha-2").map(|m| m.id),
        Some(3)
    );
    assert_eq!(
        data_member_listed_as(&members, "node-2").map(|m| m.id),
        Some(3)
    );
    assert_eq!(data_member_listed_as(&members, "node-0"), None);
    assert_eq!(data_member_listed_as(&members, "app-ha-9"), None);
}

/// The audit names the server as the actor and records how it went.
#[test]
fn the_failover_is_audited_as_the_servers_own_action() {
    use temps_core::AuditOperation;

    let mut service = encrypted_service_model(7, serde_json::json!({}));
    service.name = "orders-db".to_string();
    let mut failover = UnwritablePrimaryFailover {
        primary: "app-ha-1".to_string(),
        standby: "app-ha-2".to_string(),
        member_id: 3,
        unwritable_for: Duration::from_secs(64),
        outcome: Ok(()),
    };
    let audit = UnwritablePrimaryFailoverAudit::new(&service, &failover);
    assert_eq!(audit.user_id(), None);
    assert_eq!(
        audit.operation_type(),
        "EXTERNAL_SERVICE_CLUSTER_UNWRITABLE_PRIMARY_FAILOVER"
    );
    let json = AuditOperation::serialize(&audit).expect("serialize");
    assert!(json.contains("\"outcome\":\"requested\""), "{json}");
    assert!(json.contains("\"unwritable_for_secs\":64"), "{json}");
    assert!(!json.contains("\"error\""), "{json}");

    failover.outcome = Err(UnwritablePrimaryFailoverError::PromotionRejected {
        service_id: 7,
        primary: "app-ha-1".to_string(),
        standby: "app-ha-2".to_string(),
        reason: "cannot fail over: group 0 has no stable primary".to_string(),
    });
    let json = AuditOperation::serialize(&UnwritablePrimaryFailoverAudit::new(&service, &failover))
        .expect("serialize");
    assert!(json.contains("\"outcome\":\"failed\""), "{json}");
    assert!(
        json.contains(
            "the monitor of cluster service 7 rejected promoting app-ha-2 away from app-ha-1"
        ),
        "{json}"
    );
}

/// F-ha-21: a primary in `wait_primary` acknowledged writes without a
/// synchronous standby, which a failover would lose: no request.
#[test]
fn a_primary_without_a_synchronous_standby_is_not_failed_over() {
    for state in ["wait_primary", "single"] {
        let mut report = stuck_primary_report();
        report.members[0].reported_state = state.to_string();
        report.members[0].goal_state = state.to_string();
        let verdict = unwritable_primary_verdict(&report);
        assert!(
            matches!(&verdict, UnwritablePrimaryVerdict::Hold { reason, .. }
                if reason.contains(&format!("last reported {state}, not primary"))),
            "{state}: {verdict:?}"
        );
    }
}

/// F-ha-21: a standby behind the primary's last reported WAL position may
/// miss acknowledged writes, and a position the monitor does not give
/// cannot be shown to be caught up: no request.
#[test]
fn a_lagging_or_unknown_standby_position_means_no_request() {
    let mut lagging = stuck_primary_report();
    lagging.members[0].reported_lsn = Some(0x0300_0100);
    lagging.members[1].reported_lsn = Some(0x0300_00F8);
    let verdict = unwritable_primary_verdict(&lagging);
    assert!(
        matches!(&verdict, UnwritablePrimaryVerdict::Hold { reason, .. }
            if reason.contains("0/03000100") && reason.contains("'app-ha-2' at 0/030000F8")),
        "{verdict:?}"
    );

    let mut unknown_standby = stuck_primary_report();
    unknown_standby.members[1].reported_lsn = None;
    assert!(matches!(
        unwritable_primary_verdict(&unknown_standby),
        UnwritablePrimaryVerdict::Hold { .. }
    ));

    let mut unknown_primary = stuck_primary_report();
    unknown_primary.members[0].reported_lsn = None;
    let verdict = unwritable_primary_verdict(&unknown_primary);
    assert!(
        matches!(&verdict, UnwritablePrimaryVerdict::Hold { reason, .. }
            if reason.contains("no WAL position")),
        "{verdict:?}"
    );

    // A standby past the primary's position is fine; one caught up is
    // chosen over a preferred one that lags.
    let mut ahead = stuck_primary_report();
    ahead.members[1].reported_lsn = Some(0x0300_0100);
    assert_eq!(unwritable_primary_verdict(&ahead), fail_over());
    let mut preferred = cluster_member_health("app-ha-3", "secondary");
    preferred.candidate_priority = 150;
    preferred.reported_lsn = Some(0x0200_0000);
    ahead.members.push(preferred);
    assert_eq!(unwritable_primary_verdict(&ahead), fail_over());
}

/// Right before asking, the monitor is read again: any member changing
/// state, or the verdict changing (a standby falling behind), skips it.
#[test]
fn the_request_is_skipped_when_the_cluster_changed_since_the_decision() {
    let decided = fail_over();
    let formation = formation();
    assert_eq!(
        decision_still_holds(
            &decided,
            &formation,
            &stuck_primary_report(),
            &|_: &str| Ok(())
        ),
        Ok(())
    );

    let mut moved = stuck_primary_report();
    moved.members[1].goal_state = "prepare_promotion".to_string();
    let changed =
        decision_still_holds(&decided, &formation, &moved, &|_: &str| Ok(())).unwrap_err();
    assert!(changed.contains("formation changed"), "{changed}");
    assert!(
        changed.contains("app-ha-2=secondary→prepare_promotion"),
        "{changed}"
    );

    let mut behind = stuck_primary_report();
    behind.members[0].reported_lsn = Some(0x0400_0000);
    let changed =
        decision_still_holds(&decided, &formation, &behind, &|_: &str| Ok(())).unwrap_err();
    assert!(changed.contains("verdict changed"), "{changed}");
}

/// The 60s bound is of one unchanged formation: a member changing state
/// starts it over.
#[test]
fn a_formation_change_restarts_the_bound() {
    let episodes = UnwritablePrimaryEpisodes::default();
    let t0 = Instant::now();
    assert!(!episodes.should_ask(7, &fail_over(), &formation(), t0));
    let mut moved = stuck_primary_report();
    moved.members[1].reported_state = "catchingup".to_string();
    moved.members[1].goal_state = "catchingup".to_string();
    let hold = unwritable_primary_verdict(&moved);
    assert!(!episodes.should_ask(
        7,
        &hold,
        &FormationState::of(&moved),
        t0 + Duration::from_secs(30)
    ));
    assert!(!episodes.should_ask(7, &fail_over(), &formation(), t0 + Duration::from_secs(70)));
    assert!(episodes.should_ask(7, &fail_over(), &formation(), t0 + Duration::from_secs(130)));
}

/// Greptile on #2323: the request is made only while the cluster, read
/// under its row lock, is still a running Postgres cluster. A Stop, Start,
/// Retry, member restart or upgrade under way, or a finished Stop, skips it.
#[test]
fn only_a_running_postgres_cluster_may_be_failed_over() {
    let mut service = encrypted_service_model(7, serde_json::json!({}));
    service.topology = "cluster".to_string();
    service.service_type = "postgres".to_string();
    service.status = "running".to_string();
    assert_eq!(lifecycle_allows_failover(&service), Ok(()));
    for status in [
        "stopping",
        "stopped",
        "starting",
        "restarting",
        "upgrading",
        "failed",
    ] {
        service.status = status.to_string();
        let reason = lifecycle_allows_failover(&service).unwrap_err();
        assert!(
            reason.contains(&format!("'{status}'")),
            "{status}: {reason}"
        );
    }
    service.status = "running".to_string();
    service.topology = "standalone".to_string();
    assert!(lifecycle_allows_failover(&service).is_err());
}

/// Every failure names the cluster and the members involved.
#[test]
fn failover_errors_name_the_cluster_and_members() {
    let not_eligible = UnwritablePrimaryFailoverError::NotEligible {
        service_id: 7,
        primary: "app-ha-1".to_string(),
        standby: "app-ha-2".to_string(),
        reason: "its status is now 'stopping', not running".to_string(),
    };
    assert_eq!(
        not_eligible.to_string(),
        "cluster service 7 no longer qualifies for a failover from app-ha-1 to app-ha-2: its \
         status is now 'stopping', not running"
    );
    let timed_out = UnwritablePrimaryFailoverError::TimedOut {
        service_id: 7,
        standby: "app-ha-2".to_string(),
        timeout_secs: 30,
    };
    assert!(timed_out.to_string().contains("service 7"));
    assert!(timed_out.to_string().contains("app-ha-2"));
}

fn cluster_row(status: &str) -> external_services::Model {
    let mut service = encrypted_service_model(7, serde_json::json!({}));
    service.topology = "cluster".to_string();
    service.service_type = "postgres".to_string();
    service.status = status.to_string();
    service
}

fn not_eligible(reason: String) -> UnwritablePrimaryFailoverError {
    UnwritablePrimaryFailoverError::NotEligible {
        service_id: 7,
        primary: "app-ha-1".to_string(),
        standby: "app-ha-2".to_string(),
        reason,
    }
}

/// A manager over a mock database that answers `SET LOCAL lock_timeout`
/// and then returns `row` for the locked read.
fn manager_reading(
    row: external_services::Model,
) -> Option<(
    std::sync::Arc<ExternalServiceManager>,
    std::sync::Arc<sea_orm::DatabaseConnection>,
)> {
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};
    let db = std::sync::Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_exec_results([MockExecResult::default()])
            .append_query_results([vec![row]])
            .into_connection(),
    );
    let manager = crate::services::test_support::mock_manager(db.clone())?;
    Some((manager, db))
}

fn transaction_log(
    manager: std::sync::Arc<ExternalServiceManager>,
    db: std::sync::Arc<sea_orm::DatabaseConnection>,
) -> String {
    drop(manager);
    format!(
        "{:?}",
        std::sync::Arc::try_unwrap(db)
            .ok()
            .map(|db| db.into_transaction_log())
    )
}

/// Greptile on #2323: the cluster is checked under the row lock lifecycle
/// actions take (`FOR UPDATE`), waiting for it a bounded time, so a Stop
/// that began first is seen and nothing runs under the lock.
#[tokio::test]
async fn a_stopping_cluster_is_seen_under_the_lifecycle_row_lock() {
    let Some((manager, db)) = manager_reading(cluster_row("stopping")) else {
        eprintln!("Docker not available, skipping");
        return;
    };
    let ran = std::sync::atomic::AtomicBool::new(false);
    let result = manager
        .with_running_cluster_held(7, None, not_eligible, |_| async {
            ran.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        })
        .await;
    assert!(
        matches!(&result, Err(UnwritablePrimaryFailoverError::NotEligible { reason, .. })
            if reason == "its status is now 'stopping', not running"),
        "{result:?}"
    );
    assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));
    let log = transaction_log(manager, db);
    assert!(log.contains("SET LOCAL lock_timeout = '5000ms'"), "{log}");
    assert!(log.contains("FOR UPDATE"), "{log}");
}

/// Greptile on #2323: a monitor that does not answer cannot hold the row
/// lock or its connection: past the bound the step is abandoned, the
/// transaction rolled back, and nothing was asked.
#[tokio::test(start_paused = true)]
async fn a_stalled_monitor_releases_the_row_lock_within_the_bound() {
    let Some((manager, db)) = manager_reading(cluster_row("running")) else {
        eprintln!("Docker not available, skipping");
        return;
    };
    let started = tokio::time::Instant::now();
    let result: Result<(), _> = manager
        .with_running_cluster_held(7, None, not_eligible, |_| std::future::pending())
        .await;
    assert!(
        matches!(
            result,
            Err(UnwritablePrimaryFailoverError::LockHeldTooLong {
                service_id: 7,
                limit_secs: 10
            })
        ),
        "{result:?}"
    );
    assert_eq!(started.elapsed(), FAILOVER_LOCK_HELD_AT_MOST);
    let log = transaction_log(manager, db);
    assert!(log.contains("FOR UPDATE"), "{log}");
    assert!(log.contains("ROLLBACK"), "the lock is released: {log}");
}

/// A step that finishes in time commits, releasing the lock.
#[tokio::test]
async fn a_request_made_in_time_commits_and_releases_the_lock() {
    let Some((manager, db)) = manager_reading(cluster_row("running")) else {
        eprintln!("Docker not available, skipping");
        return;
    };
    let value = manager
        .with_running_cluster_held(7, None, not_eligible, |_| async { Ok(42) })
        .await
        .expect("held and run");
    assert_eq!(value, 42);
    let log = transaction_log(manager, db);
    assert!(log.contains("COMMIT"), "{log}");
}

/// At most two requests are in flight across all clusters.
#[test]
fn failover_requests_are_bounded_across_clusters() {
    let episodes = UnwritablePrimaryEpisodes::default();
    assert_eq!(
        episodes.requests.available_permits(),
        MAX_CONCURRENT_FAILOVER_REQUESTS
    );
    assert_eq!(MAX_CONCURRENT_FAILOVER_REQUESTS, 2);
}

/// Greptile on #2323: a request queued for a slot is made only in the
/// episode it was asked in. If the cluster wrote again and failed anew
/// while it waited, the new episode has not had its 60s: it is dropped.
#[tokio::test(start_paused = true)]
async fn a_queued_request_is_dropped_when_its_episode_ended_while_it_waited() {
    let episodes = std::sync::Arc::new(UnwritablePrimaryEpisodes::default());
    let long_ago = Instant::now()
        .checked_sub(Duration::from_secs(120))
        .expect("a monotonic clock running for two minutes");
    let generation = {
        assert!(!episodes.should_ask(7, &fail_over(), &formation(), long_ago));
        episodes
            .ask_in_episode(
                7,
                &fail_over(),
                &formation(),
                long_ago + Duration::from_secs(60),
            )
            .expect("asked once due")
    };

    // Both slots are busy: the request queues.
    let busy = episodes
        .requests
        .acquire_many(MAX_CONCURRENT_FAILOVER_REQUESTS as u32)
        .await
        .expect("open semaphore");
    let queued = tokio::spawn({
        let episodes = episodes.clone();
        async move {
            episodes
                .request_slot(7, generation, Instant::now)
                .await
                .is_some()
        }
    });
    tokio::task::yield_now().await;

    // The cluster writes again, then fails anew.
    episodes.should_ask(
        7,
        &UnwritablePrimaryVerdict::Writable,
        &formation(),
        Instant::now(),
    );
    episodes.should_ask(7, &fail_over(), &formation(), Instant::now());

    drop(busy);
    assert!(
        !queued.await.expect("join"),
        "the queued request must be dropped"
    );

    // A request whose episode is still current and due gets its slot.
    assert!(!episodes.should_ask(8, &fail_over(), &formation(), long_ago));
    let generation = episodes
        .ask_in_episode(
            8,
            &fail_over(),
            &formation(),
            long_ago + Duration::from_secs(60),
        )
        .expect("asked once due");
    assert!(episodes
        .request_slot(8, generation, Instant::now)
        .await
        .is_some());
}

/// CodeRabbit on #2323: a primary failing its check while it applies a new
/// setting (`apply_settings`, writable to the probe) takes no writes, so
/// the console shows the outage. Temps' own failover still waits for a
/// `primary`.
#[test]
fn a_primary_failing_its_check_mid_apply_settings_is_an_outage() {
    let mut report = stuck_primary_report();
    report.members[0].reported_state = "apply_settings".to_string();
    report.members[0].goal_state = "apply_settings".to_string();
    assert_eq!(
        crate::services::cluster_state::unwritable_primary(&report).map(|m| m.nodename.as_str()),
        Some("app-ha-1")
    );
    let protection = report.protection();
    assert_eq!(protection.state, ClusterProtectionState::NotProtected);
    assert!(
        protection.detail.starts_with(NOT_ACCEPTING_WRITES),
        "{}",
        protection.detail
    );
    assert!(matches!(
        unwritable_primary_verdict(&report),
        UnwritablePrimaryVerdict::Hold { .. }
    ));
}

/// CodeRabbit on #2323: the retry cooldown is for requests the monitor
/// received. When the fresh read skips the request, the ask is given back
/// and the next check that qualifies asks at once; a stale give-back does
/// not touch a later episode.
#[test]
fn a_request_that_was_not_sent_starts_no_cooldown() {
    let episodes = UnwritablePrimaryEpisodes::default();
    let start = Instant::now();
    assert!(!episodes.should_ask(7, &fail_over(), &formation(), start));
    let generation = episodes
        .ask_in_episode(
            7,
            &fail_over(),
            &formation(),
            start + Duration::from_secs(60),
        )
        .expect("due");
    // Without the give-back the next ask waits the full cooldown.
    assert!(!episodes.should_ask(
        7,
        &fail_over(),
        &formation(),
        start + Duration::from_secs(90)
    ));
    episodes.release(7, generation);
    assert!(episodes.should_ask(
        7,
        &fail_over(),
        &formation(),
        start + Duration::from_secs(90)
    ));

    // A give-back of an ended episode leaves the current one's ask alone.
    episodes.should_ask(7, &UnwritablePrimaryVerdict::Writable, &formation(), start);
    assert!(!episodes.should_ask(7, &fail_over(), &formation(), start));
    let current = episodes
        .ask_in_episode(
            7,
            &fail_over(),
            &formation(),
            start + Duration::from_secs(60),
        )
        .expect("due");
    assert_ne!(current, generation);
    episodes.release(7, generation);
    assert!(!episodes.should_ask(
        7,
        &fail_over(),
        &formation(),
        start + Duration::from_secs(90)
    ));
}

/// CodeRabbit on #2323: a standby whose removal began (`removing`), or in
/// any lifecycle state but running, is never promoted by Temps, even while
/// the monitor still reports it healthy.
#[test]
fn only_a_running_standby_is_promoted() {
    let mut member = crate::services::test_support::cluster_member(2, "replica", "running");
    assert_eq!(standby_member_allows_promotion(&member), Ok(()));
    for status in [
        crate::services::MEMBER_REMOVING_STATUS,
        "failed",
        "stopped",
        "creating",
    ] {
        member.status = status.to_string();
        let refused = standby_member_allows_promotion(&member).expect_err(status);
        assert!(
            refused.contains(status) && refused.contains("postgres-ha-2"),
            "{refused}"
        );
    }
}

/// CodeRabbit on #2323: a standby whose keeper report is stale is not
/// offered as the one to promote, the same bound the failover uses; and a
/// failover Temps holds says why instead of an unconditional instruction.
#[test]
fn a_stale_standby_is_not_offered_and_a_held_failover_says_why() {
    let mut report = stuck_primary_report();
    report.members[1].seconds_since_report = 40;
    assert!(matches!(
        unwritable_primary_verdict(&report),
        UnwritablePrimaryVerdict::Hold { .. }
    ));
    let detail = report.protection().detail;
    assert!(
        detail.contains("No standby is ready to take over"),
        "{detail}"
    );
    assert!(!detail.contains("app-ha-2 can take over"), "{detail}");

    let mut report = stuck_primary_report();
    report.members[0].reported_state = "wait_primary".to_string();
    report.members[0].goal_state = "wait_primary".to_string();
    let detail = report.protection().detail;
    assert!(
        detail.contains("Temps is not asking the monitor to fail over: ")
            && detail.contains("Do not promote a standby by hand"),
        "{detail}"
    );
    // CodeRabbit on #2323: a held failover never comes with advice to
    // promote, as the hold may be what keeps acknowledged writes.
    assert!(!detail.contains("promote it"), "{detail}");

    // A healthy primary with only a stale standby is not protected either.
    let mut healthy = health_report(vec![
        cluster_member_health("app-ha-1", "primary"),
        cluster_member_health("app-ha-2", "secondary"),
    ]);
    healthy.members[1].seconds_since_report = 40;
    assert_ne!(
        healthy.protection().state,
        ClusterProtectionState::Protected
    );
}

/// CodeRabbit on #2323: mid-failover (`demoted` next to
/// `prepare_promotion`) no member takes writes, so the outage stays shown
/// until one reports a writable state, a ready standby notwithstanding.
#[test]
fn a_failover_without_a_writer_is_not_protected() {
    let report = health_report(vec![
        cluster_member_health("app-ha-1", "demoted"),
        cluster_member_health("app-ha-2", "prepare_promotion"),
        cluster_member_health("app-ha-3", "secondary"),
    ]);
    let protection = report.protection();
    assert_eq!(protection.state, ClusterProtectionState::NotProtected);
    assert!(
        protection.detail.starts_with(NOT_ACCEPTING_WRITES)
            && protection.detail.contains("failover is in progress"),
        "{}",
        protection.detail
    );
}

/// Greptile on #2323: everything read while the row lock is held goes
/// through the lock's own transaction. On a pool of one connection
/// (`TEMPS_DB_MAX_CONNECTIONS=1`) a read through the pool would wait for
/// the connection the lock holds, and the failover would never be asked.
/// The standby's member row is read under the lock, so a removal is seen.
#[tokio::test]
async fn the_standby_is_checked_under_the_lock_on_a_one_connection_pool() {
    use sea_orm::{ActiveModelTrait, Set};
    let database = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(database) => database,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            println!("Docker runtime unavailable, skipping");
            return;
        }
        Err(error) => panic!("could not create the test database: {error}"),
    };
    let mut options = sea_orm::ConnectOptions::new(database.database_url.clone());
    options
        .max_connections(1)
        .min_connections(1)
        .acquire_timeout(Duration::from_secs(3));
    let db = std::sync::Arc::new(
        sea_orm::Database::connect(options)
            .await
            .expect("a one-connection pool"),
    );
    let Some(manager) = crate::services::test_support::mock_manager(db.clone()) else {
        println!("Docker not available, skipping");
        return;
    };
    let now = chrono::Utc::now();
    let service = external_services::ActiveModel {
        name: Set("orders-db".to_string()),
        service_type: Set("postgres".to_string()),
        status: Set("running".to_string()),
        topology: Set("cluster".to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("service");
    let standby = service_members::ActiveModel {
        service_id: Set(service.id),
        role: Set("replica".to_string()),
        container_name: Set("app-ha-2".to_string()),
        status: Set("running".to_string()),
        ordinal: Set(2),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("standby member");

    let held = tokio::time::timeout(
        Duration::from_secs(20),
        manager.with_running_cluster_held(service.id, Some(standby.id), not_eligible, |_| async {
            Ok(())
        }),
    )
    .await
    .expect("the lock's own reads never wait for the pool");
    assert!(held.is_ok(), "{held:?}");

    let mut removing: service_members::ActiveModel = standby.clone().into();
    removing.status = Set(crate::services::MEMBER_REMOVING_STATUS.to_string());
    removing.update(db.as_ref()).await.expect("mark removing");
    let ran = std::sync::atomic::AtomicBool::new(false);
    let held = tokio::time::timeout(
        Duration::from_secs(20),
        manager.with_running_cluster_held(service.id, Some(standby.id), not_eligible, |_| async {
            ran.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }),
    )
    .await
    .expect("the lock's own reads never wait for the pool");
    assert!(
        matches!(&held, Err(UnwritablePrimaryFailoverError::NotEligible { reason, .. })
            if reason.contains("'removing'")),
        "{held:?}"
    );
    assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));

    // CodeRabbit on #2326: the step ranks the standbys on their rows as
    // read under the lock, not as they were when the failover was decided.
    let mut running: service_members::ActiveModel = standby.clone().into();
    running.status = Set("running".to_string());
    running.update(db.as_ref()).await.expect("mark running");
    let other = service_members::ActiveModel {
        service_id: Set(service.id),
        role: Set("replica".to_string()),
        container_name: Set("app-ha-3".to_string()),
        status: Set("running".to_string()),
        ordinal: Set(3),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("second standby");
    let decided_on = service_members::Entity::find()
        .filter(service_members::Column::ServiceId.eq(service.id))
        .all(db.as_ref())
        .await
        .expect("members before the lock");
    assert!(temps_allows_promoting(&decided_on)("app-ha-3").is_ok());
    let mut removing: service_members::ActiveModel = other.into();
    removing.status = Set(crate::services::MEMBER_REMOVING_STATUS.to_string());
    removing.update(db.as_ref()).await.expect("mark removing");
    let held = tokio::time::timeout(
        Duration::from_secs(20),
        manager.with_running_cluster_held(
            service.id,
            Some(standby.id),
            not_eligible,
            |locked| async move {
                Ok((
                    temps_allows_promoting(&locked)("app-ha-2"),
                    temps_allows_promoting(&locked)("app-ha-3"),
                ))
            },
        ),
    )
    .await
    .expect("the lock's own reads never wait for the pool");
    let (chosen, other) = held.expect("the lock is held");
    assert_eq!(chosen, Ok(()));
    assert!(
        other
            .as_ref()
            .is_err_and(|reason| reason.contains("'removing'")),
        "{other:?}"
    );
}

/// CodeRabbit on #2323: a request that sends nothing (the row lock timed
/// out, the members could not be read, the standby is unknown) starts no
/// cooldown; while one is on its way no second one is asked; and the
/// cooldown counts from when a promotion was sent, not from when the
/// request queued.
#[test]
fn the_cooldown_counts_only_from_a_promotion_sent() {
    let episodes = UnwritablePrimaryEpisodes::default();
    let start = Instant::now();
    let at = |secs| start + Duration::from_secs(secs);
    assert!(!episodes.should_ask(7, &fail_over(), &formation(), start));

    let generation = episodes
        .ask_in_episode(7, &fail_over(), &formation(), at(60))
        .expect("due");
    assert_eq!(
        episodes.ask_in_episode(7, &fail_over(), &formation(), at(61)),
        None,
        "one request at a time"
    );
    // Nothing was sent: the reservation ends with the request.
    drop(RequestReservation::new(&episodes, 7, generation));
    let generation = episodes
        .ask_in_episode(7, &fail_over(), &formation(), at(62))
        .expect("asked again at once");

    // Queued four minutes, then sent.
    {
        let _reservation = RequestReservation::new(&episodes, 7, generation);
        assert!(episodes.dispatch(7, generation, at(300)));
    }
    assert!(!episodes.should_ask(7, &fail_over(), &formation(), at(400)));
    assert!(!episodes.should_ask(7, &fail_over(), &formation(), at(599)));
    assert!(episodes.should_ask(7, &fail_over(), &formation(), at(600)));
}

/// CodeRabbit on #2323: under the lock, right before sending, the request
/// is sent only in the episode it was asked in, and a primary found
/// writable again ends that episode, so a relapse waits the full 60s.
#[test]
fn a_promotion_is_sent_only_in_its_own_due_episode() {
    let episodes = UnwritablePrimaryEpisodes::default();
    let start = Instant::now()
        .checked_sub(Duration::from_secs(120))
        .expect("a monotonic clock running for two minutes");
    assert!(!episodes.should_ask(7, &fail_over(), &formation(), start));
    let generation = episodes
        .ask_in_episode(
            7,
            &fail_over(),
            &formation(),
            start + Duration::from_secs(60),
        )
        .expect("due");
    let report = stuck_primary_report();
    assert_eq!(
        send_only_while_due(
            &episodes,
            7,
            generation,
            &fail_over(),
            &formation(),
            &report,
            &|_: &str| Ok(())
        ),
        Ok(())
    );

    // The episode ended and a new one began while the request waited.
    episodes.clear(7);
    let restart = Instant::now();
    assert!(!episodes.should_ask(7, &fail_over(), &formation(), restart));
    let refused = send_only_while_due(
        &episodes,
        7,
        generation,
        &fail_over(),
        &formation(),
        &report,
        &|_: &str| Ok(()),
    )
    .expect_err("another episode");
    assert!(refused.contains("episode ended"), "{refused}");

    // The primary takes writes again: its episode ends.
    let current = episodes
        .ask_in_episode(
            7,
            &fail_over(),
            &formation(),
            restart + Duration::from_secs(60),
        )
        .expect("due");
    let writable = health_report(vec![
        cluster_member_health("app-ha-1", "primary"),
        cluster_member_health("app-ha-2", "secondary"),
    ]);
    assert!(send_only_while_due(
        &episodes,
        7,
        current,
        &fail_over(),
        &formation(),
        &writable,
        &|_: &str| Ok(())
    )
    .is_err());
    assert_eq!(episodes.unwritable_for(7, Instant::now()), None);
}

/// CodeRabbit on #2323: once the step succeeded (the monitor accepted the
/// promotion), a commit of the lock's transaction that fails does not
/// turn it into a failure: the transaction wrote nothing.
#[tokio::test]
async fn a_failed_commit_after_the_step_succeeded_keeps_its_result() {
    use sea_orm::{ActiveModelTrait, ConnectionTrait, Set};
    let database = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(database) => database,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            println!("Docker runtime unavailable, skipping");
            return;
        }
        Err(error) => panic!("could not create the test database: {error}"),
    };
    let mut options = sea_orm::ConnectOptions::new(database.database_url.clone());
    options.max_connections(1).min_connections(1);
    let db = std::sync::Arc::new(
        sea_orm::Database::connect(options)
            .await
            .expect("a one-connection pool"),
    );
    let Some(manager) = crate::services::test_support::mock_manager(db.clone()) else {
        println!("Docker not available, skipping");
        return;
    };
    let now = chrono::Utc::now();
    let service = external_services::ActiveModel {
        name: Set("orders-db".to_string()),
        service_type: Set("postgres".to_string()),
        status: Set("running".to_string()),
        topology: Set("cluster".to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("service");
    // The pool's only connection: the one the lock's transaction uses.
    let pid: i32 = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT pg_backend_pid()",
        ))
        .await
        .expect("read the backend pid")
        .and_then(|row| row.try_get_by_index(0).ok())
        .expect("a pid");
    let other = database.connection_arc();
    let held = manager
        .with_running_cluster_held(service.id, None, not_eligible, |_| async {
            other
                .execute_unprepared(&format!("SELECT pg_terminate_backend({pid})"))
                .await
                .expect("end the lock's connection");
            Ok(42)
        })
        .await;
    assert!(matches!(held, Ok(42)), "{held:?}");
}

/// Two quorum standbys behind a primary that last reported `lsn`.
fn two_standby_report(behind_priority: i32, ahead_lsn: i64) -> ClusterHealthReport {
    let mut report = stuck_primary_report();
    report.members[1].candidate_priority = behind_priority;
    let mut ahead = cluster_member_health("app-ha-3", "secondary");
    ahead.candidate_priority = 50;
    ahead.reported_lsn = Some(ahead_lsn);
    report.members.push(ahead);
    report
}

/// CodeRabbit on #2326: with two quorum standbys (`ANY 1`) a commit can be
/// acknowledged by one of them alone after the primary's last report. A
/// standby that only reached the primary's reported position is behind
/// that one, and is never promoted, whatever its priority: the most
/// advanced standby is, and priority only breaks a tie.
#[test]
fn a_standby_behind_another_quorum_standby_is_never_promoted() {
    let primary_lsn = 0x0300_0000;
    // app-ha-2 (priority 100) is at the primary's reported position;
    // app-ha-3 (priority 50) received a commit past it.
    let report = two_standby_report(100, primary_lsn + 0x100);
    assert_eq!(
        unwritable_primary_verdict(&report),
        UnwritablePrimaryVerdict::FailOver {
            primary: "app-ha-1".to_string(),
            standby: "app-ha-3".to_string(),
        }
    );

    // At the same position, priority decides.
    let tied = two_standby_report(100, primary_lsn);
    assert_eq!(unwritable_primary_verdict(&tied), fail_over());

    // The most advanced standby cannot be promoted: hold, never fall back
    // to the one behind it.
    let mut unpromotable = two_standby_report(100, primary_lsn + 0x100);
    unpromotable.members[2].candidate_priority = 0;
    let UnwritablePrimaryVerdict::Hold { reason, .. } = unwritable_primary_verdict(&unpromotable)
    else {
        panic!("a failover could lose a commit only app-ha-3 acknowledged");
    };
    assert!(reason.contains("0/03000100"), "{reason}");
}

/// CodeRabbit on #2326: when the preferred standby is one Temps may not
/// promote (not running), the next eligible one at the most advanced
/// position is chosen, and the check under the lock applies the same rule.
#[test]
fn the_next_eligible_standby_is_chosen_when_the_preferred_is_not_running() {
    let report = two_standby_report(100, 0x0300_0000);
    let mut stopped = crate::services::test_support::cluster_member(2, "replica", "stopped");
    stopped.container_name = "app-ha-2".to_string();
    let mut running = crate::services::test_support::cluster_member(3, "replica", "running");
    running.container_name = "app-ha-3".to_string();
    let members = vec![stopped, running];
    let promotable = temps_allows_promoting(&members);
    let chosen = unwritable_primary_verdict_among(&report, &promotable);
    let to_third = UnwritablePrimaryVerdict::FailOver {
        primary: "app-ha-1".to_string(),
        standby: "app-ha-3".to_string(),
    };
    assert_eq!(chosen, to_third);
    assert_eq!(
        decision_still_holds(&chosen, &FormationState::of(&report), &report, &promotable),
        Ok(())
    );

    // The console's verdict skips a standby Temps lists as down, too.
    let mut console = report.clone();
    console.down_members.push(DownDataMember {
        container_name: "app-ha-2".to_string(),
        provisioning_failed: false,
        lost: false,
        unregistered: false,
        ordinal: 2,
    });
    assert_eq!(unwritable_primary_verdict(&console), to_third);

    // No eligible standby at that position: hold, and say why.
    let none = |_: &str| Err("not running".to_string());
    let UnwritablePrimaryVerdict::Hold { reason, .. } =
        unwritable_primary_verdict_among(&report, &none)
    else {
        panic!("nothing to promote");
    };
    assert!(reason.contains("can be promoted: not running"), "{reason}");
}

/// CodeRabbit on #2323: the console's verdict applies the automatic
/// request's rule from Temps' records, so it never names a standby Temps
/// would refuse, such as one being removed while the monitor still
/// reports it a healthy standby.
#[test]
fn the_console_never_names_a_standby_temps_would_refuse() {
    let mut report = two_standby_report(100, 0x0300_0000);
    let recorded = |name: &str, ordinal: i32, status: &str| RecordedDataMember {
        container_name: name.to_string(),
        ordinal,
        status: status.to_string(),
    };
    report.data_members = vec![
        recorded("app-ha-1", 1, "running"),
        recorded("app-ha-2", 2, crate::services::MEMBER_REMOVING_STATUS),
        recorded("app-ha-3", 3, "running"),
    ];
    assert_eq!(
        unwritable_primary_verdict(&report),
        UnwritablePrimaryVerdict::FailOver {
            primary: "app-ha-1".to_string(),
            standby: "app-ha-3".to_string(),
        }
    );
    report.data_members[2].status = "stopped".to_string();
    let UnwritablePrimaryVerdict::Hold { reason, .. } = unwritable_primary_verdict(&report) else {
        panic!("no standby Temps may promote");
    };
    assert!(
        reason.contains("'removing'") && reason.contains("'stopped'"),
        "{reason}"
    );
}

/// CodeRabbit on #2323: a formation change seen by a check that stops
/// before deciding (its roster read failed) still restarts the bound, so
/// a formation that changes and comes back waits a full 60s.
#[test]
fn a_formation_change_is_recorded_before_anything_can_fail() {
    let episodes = UnwritablePrimaryEpisodes::default();
    let start = Instant::now();
    let at = |secs| start + Duration::from_secs(secs);
    assert!(!episodes.should_ask(7, &fail_over(), &formation(), start));
    let mut moving = stuck_primary_report();
    moving.members[1].goal_state = "catchingup".to_string();
    // At 55s the check sees a member change state, then stops.
    episodes.observe(7, "app-ha-1", &FormationState::of(&moving), at(55));
    // At 65s the formation is back, a change again: the bound runs from
    // 65s, not from the start.
    assert!(!episodes.should_ask(7, &fail_over(), &formation(), at(65)));
    assert!(!episodes.should_ask(7, &fail_over(), &formation(), at(124)));
    assert!(episodes.should_ask(7, &fail_over(), &formation(), at(125)));
}

/// CodeRabbit on #2323: the primary and one quorum standby report the
/// same position while another quorum standby reports none. That one may
/// hold a commit only it acknowledged, so no standby can be shown to be
/// the most advanced: hold, and name the standby, whatever its health.
#[test]
fn a_quorum_standby_with_no_position_holds_the_failover() {
    let mut report = two_standby_report(100, 0x0300_0000);
    report.members[2].reported_lsn = None;
    let verdict = unwritable_primary_verdict(&report);
    assert!(
        matches!(&verdict, UnwritablePrimaryVerdict::Hold { reason, .. }
            if reason.contains("no WAL position for quorum standby app-ha-3")),
        "{verdict:?}"
    );

    // An unhealthy quorum standby can still have acknowledged a commit.
    report.members[2].health = 0;
    assert!(matches!(
        unwritable_primary_verdict(&report),
        UnwritablePrimaryVerdict::Hold { .. }
    ));

    // A standby outside the quorum acknowledges nothing: its position does
    // not matter.
    report.members[2].replication_quorum = false;
    assert_eq!(unwritable_primary_verdict(&report), fail_over());
}

/// CodeRabbit on #2323: a check that read the cluster before the current
/// episode began (it stalled while a later check saw the formation change)
/// never starts an episode back in time, so the bound still runs from the
/// latest change.
#[test]
fn a_stale_check_never_moves_an_episode_back_in_time() {
    let episodes = UnwritablePrimaryEpisodes::default();
    let start = Instant::now();
    let at = |secs| start + Duration::from_secs(secs);
    assert!(!episodes.should_ask(7, &fail_over(), &formation(), start));
    let mut moving = stuck_primary_report();
    moving.members[1].goal_state = "catchingup".to_string();
    let moving = FormationState::of(&moving);
    // At 70s a check sees a member change state.
    episodes.observe(7, "app-ha-1", &moving, at(70));
    // A check that read the cluster at 50s finishes only now: it neither
    // asks nor replaces the episode begun at 70s.
    episodes.observe(7, "app-ha-1", &formation(), at(50));
    assert!(!episodes.should_ask(7, &fail_over(), &formation(), at(50)));
    assert_eq!(
        episodes.unwritable_for(7, at(75)),
        Some(Duration::from_secs(5))
    );
    // The formation comes back at 111s: a change, whose bound runs from
    // there.
    assert!(!episodes.should_ask(7, &fail_over(), &formation(), at(111)));
    assert!(!episodes.should_ask(7, &fail_over(), &formation(), at(170)));
    assert!(episodes.should_ask(7, &fail_over(), &formation(), at(171)));
}

/// CodeRabbit on #2326: a check that read the primary unwritable, then
/// waited on the member query while a later check found it writing again,
/// starts nothing when it resumes. A relapse waits the full 60s from when
/// it is seen, not from the stale read.
#[test]
fn a_check_older_than_a_recovery_starts_no_episode() {
    let episodes = UnwritablePrimaryEpisodes::default();
    let start = Instant::now()
        .checked_sub(Duration::from_secs(120))
        .expect("a monotonic clock running for two minutes");
    assert!(!episodes.should_ask(7, &fail_over(), &formation(), start));
    // A check reads the primary unwritable at 10s, records it, and waits.
    let stale = start + Duration::from_secs(10);
    episodes.observe(7, "app-ha-1", &formation(), stale);
    // A later check finds the primary writing again.
    episodes.clear(7);
    // The waiting check resumes: it neither asks nor starts an episode.
    assert_eq!(
        episodes.ask_in_episode(7, &fail_over(), &formation(), stale),
        None
    );
    episodes.observe(7, "app-ha-1", &formation(), stale);
    assert_eq!(episodes.unwritable_for(7, Instant::now()), None);
    // The primary fails again: the bound runs from then.
    let relapse = Instant::now();
    assert!(!episodes.should_ask(7, &fail_over(), &formation(), relapse));
    assert!(!episodes.should_ask(
        7,
        &fail_over(),
        &formation(),
        relapse + Duration::from_secs(59)
    ));
    assert!(episodes.should_ask(
        7,
        &fail_over(),
        &formation(),
        relapse + Duration::from_secs(60)
    ));
}
