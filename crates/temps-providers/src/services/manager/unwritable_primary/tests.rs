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

    assert!(!episodes.should_ask(7, &fail_over(), t0));
    assert!(!episodes.should_ask(7, &fail_over(), at(30)));
    assert!(episodes.should_ask(7, &fail_over(), at(60)));
    assert_eq!(
        episodes.unwritable_for(7, at(60)),
        Some(Duration::from_secs(60))
    );
    assert!(!episodes.should_ask(7, &fail_over(), at(90)));
    assert!(!episodes.should_ask(7, &fail_over(), at(60 + 299)));
    assert!(episodes.should_ask(7, &fail_over(), at(60 + 300)));

    // Writing again ends the episode.
    assert!(!episodes.should_ask(7, &UnwritablePrimaryVerdict::Writable, at(400)));
    assert!(episodes.is_empty());
    assert!(!episodes.should_ask(7, &fail_over(), at(401)));
    assert!(episodes.should_ask(7, &fail_over(), at(461)));

    // Another stuck primary is another episode.
    let other = UnwritablePrimaryVerdict::FailOver {
        primary: "app-ha-2".to_string(),
        standby: "app-ha-1".to_string(),
    };
    assert!(!episodes.should_ask(7, &other, at(462)));
    assert!(episodes.should_ask(7, &other, at(522)));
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
    assert!(!episodes.should_ask(7, &hold, t0));
    assert!(!episodes.should_ask(7, &hold, t0 + Duration::from_secs(90)));
    assert!(episodes.should_ask(7, &fail_over(), t0 + Duration::from_secs(95)));

    episodes.should_ask(8, &hold, t0);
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

    failover.outcome = Err("pg_autoctl perform promotion failed (exit 1)".to_string());
    let json = AuditOperation::serialize(&UnwritablePrimaryFailoverAudit::new(&service, &failover))
        .expect("serialize");
    assert!(json.contains("\"outcome\":\"failed\""), "{json}");
    assert!(json.contains("perform promotion failed"), "{json}");
}
