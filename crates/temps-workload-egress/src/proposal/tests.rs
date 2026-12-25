// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The pure half on fixed input; the whole service over a real database.

use std::sync::Arc;

use chrono::{Duration, Utc};
use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
use temps_network_policy::NetworkPolicyService;
use temps_otel::types::LogDestination;
use temps_workload::{WorkloadKind, WorkloadRef};
use temps_workload_netpol::ConnectionOutcome;

use super::*;
use crate::service::EgressRecordingNode;
use crate::tests::{batch, fixture, record, write_switch, Fixture, ON_WORKER};

fn seen(host: Option<&str>, address: Option<&str>, port: Option<&str>) -> LogDestination {
    let now = Utc::now();
    LogDestination {
        host: host.map(str::to_string),
        port: port.map(str::to_string),
        address: address.map(str::to_string),
        connections: 3,
        first_seen: now,
        last_seen: now,
    }
}

fn status(enabled: bool, configured: bool, nodes: &[(&str, bool)]) -> EgressRecordingStatus {
    EgressRecordingStatus {
        workload_kind: "deployment".into(),
        workload_id: "1".into(),
        enabled,
        configured,
        reason_code: None,
        reason: (!configured).then(|| "the proxy is not serving".to_string()),
        setup_path: None,
        nodes: nodes
            .iter()
            .enumerate()
            .map(|(id, (name, recording))| EgressRecordingNode {
                node_id: id as i32,
                node_name: name.to_string(),
                recording: *recording,
                reason_code: None,
                reason: None,
                setup_path: None,
            })
            .collect(),
        project_id: None,
        logs_path: None,
    }
}

fn codes(warnings: &[ProposalWarning]) -> Vec<&str> {
    warnings.iter().map(|w| w.code.as_str()).collect()
}

#[test]
fn a_destination_seen_only_by_address_has_no_host() {
    let listed = destinations(
        &[
            seen(Some("203.0.113.7"), Some("203.0.113.7"), Some("443")),
            seen(Some("[2001:db8::7]"), Some("2001:db8::7"), Some("443")),
        ],
        &[],
    );
    assert_eq!(
        listed
            .iter()
            .map(|d| (d.host.as_deref(), d.address.as_deref(), d.host_addresses))
            .collect::<Vec<_>>(),
        [
            (None, Some("203.0.113.7"), 0),
            (None, Some("2001:db8::7"), 0)
        ]
    );
}

/// The store groups by what was recorded; the same destination written two
/// ways is one line, not two with one key.
#[test]
fn a_destination_recorded_in_two_ways_is_listed_once() {
    let mut mapped = seen(
        Some("[::ffff:203.0.113.7]"),
        Some("::ffff:203.0.113.7"),
        Some("443"),
    );
    mapped.connections = 4;
    mapped.first_seen -= Duration::days(2);
    let listed = destinations(
        &[
            seen(Some("api.example.com"), Some("203.0.113.9"), Some("443")),
            seen(Some("203.0.113.7"), Some("203.0.113.7"), Some("443")),
            mapped.clone(),
            seen(None, Some("203.0.113.7"), Some("8443")),
        ],
        &[],
    );
    assert_eq!(
        listed
            .iter()
            .map(|d| (d.address.as_deref(), d.port, d.connections))
            .collect::<Vec<_>>(),
        [
            (Some("203.0.113.7"), Some(443), 7),
            (Some("203.0.113.7"), Some(8443), 3),
            (Some("203.0.113.9"), Some(443), 3),
        ]
    );
    assert_eq!(listed[0].first_seen, mapped.first_seen);
}

/// Allowing a destination a deny rule covers would change nothing.
#[test]
fn a_destination_behind_a_deny_rule_is_reported() {
    let rule = |action: &str, peer: &str, port: Option<i32>| {
        let now = Utc::now();
        ParsedRule::from_row(&network_policy_rules::Model {
            id: 1,
            subject_kind: "deployment".into(),
            subject_id: 1,
            direction: "egress".into(),
            peer_kind: "cidr".into(),
            peer_ref: peer.into(),
            port_start: port,
            port_end: port,
            protocol: "tcp".into(),
            action: action.into(),
            origin: "operator".into(),
            link_table: None,
            link_id: None,
            description: None,
            created_by: None,
            created_at: now,
            updated_at: now,
        })
        .unwrap()
    };
    let listed = destinations(
        &[
            seen(Some("a.example.com"), Some("203.0.113.7"), Some("443")),
            seen(Some("b.example.com"), Some("203.0.113.7"), Some("443")),
            seen(Some("c.example.com"), Some("198.51.100.1"), Some("443")),
            seen(Some("d.example.com"), None, None),
        ],
        &[],
    );
    let warning = denied_warning(&listed, &[rule("deny", "203.0.113.0/24", None)]).unwrap();
    assert_eq!(warning.code, "denied_by_rules");
    assert!(
        warning.message.starts_with("1 destination"),
        "{}",
        warning.message
    );
    for other in [
        rule("allow", "203.0.113.0/24", None),
        rule("deny", "203.0.113.0/24", Some(80)),
        rule("deny", "192.0.2.0/24", None),
    ] {
        assert_eq!(denied_warning(&listed, &[other]), None);
    }
}

/// A record without a usable address or port is shown, so the operator
/// knows about it, and marked so it cannot be applied.
#[test]
fn a_destination_without_an_address_or_port_is_listed_but_not_applicable() {
    let listed = destinations(
        &[
            seen(Some("a.example.com"), None, Some("443")),
            seen(Some("b.example.com"), Some("not-an-address"), Some("443")),
            seen(Some("c.example.com"), Some("203.0.113.7"), Some("0")),
        ],
        &[],
    );
    assert_eq!(listed.len(), 3);
    assert_eq!(listed[0].address, None);
    assert_eq!(listed[1].address, None);
    assert_eq!(listed[2].port, None);
    assert!(listed.iter().all(|d| !d.already_allowed));
}

#[test]
fn a_host_behind_several_addresses_says_how_many() {
    let listed = destinations(
        &[
            seen(Some("cdn.example.com"), Some("203.0.113.7"), Some("443")),
            seen(Some("cdn.example.com"), Some("203.0.113.8"), Some("443")),
            seen(Some("cdn.example.com"), Some("203.0.113.8"), Some("8443")),
            seen(Some("api.example.com"), Some("203.0.113.9"), Some("443")),
        ],
        &[],
    );
    assert_eq!(listed.len(), 4);
    for destination in &listed {
        let addresses = match destination.host.as_deref() {
            Some("cdn.example.com") => 2,
            _ => 1,
        };
        assert_eq!(destination.host_addresses, addresses, "{destination:?}");
    }
}

#[test]
fn a_list_from_too_little_recording_says_so() {
    let now = Utc::now();
    let on = status(true, true, &[("control-plane", true)]);
    let ago = |days: i64| now - Duration::days(days);
    let within = |status: &EgressRecordingStatus, since: Option<i64>, first: Option<i64>, days| {
        recording_warnings(
            "environment",
            status,
            since.map(ago),
            first.map(ago),
            days,
            now,
        )
    };
    let warn = |status: &EgressRecordingStatus, since, first| within(status, since, first, 30);
    assert!(warn(&on, Some(7), Some(7)).is_empty(), "a week is enough");
    let short = warn(&on, Some(2), Some(2));
    assert_eq!(codes(&short), ["recording_short"]);
    assert!(short[0].message.contains("2 days"), "{}", short[0].message);

    // On for long, but the running workload was deployed again only lately.
    let late = warn(&on, Some(20), Some(1));
    assert_eq!(codes(&late), ["recording_short"]);
    assert!(late[0].message.contains("1 day ago"), "{}", late[0].message);
    let nothing = warn(&on, Some(20), None);
    assert_eq!(codes(&nothing), ["recording_short"]);
    assert!(
        nothing[0].message.contains("Nothing was recorded"),
        "{}",
        nothing[0].message
    );

    // On for long, but the operator looks at less than a week of it.
    for since in [Some(20), None] {
        let glimpse = within(&on, since, Some(1), 1);
        assert_eq!(codes(&glimpse), ["recording_short"]);
        assert!(
            glimpse[0].message.contains("last 1 day"),
            "{}",
            glimpse[0].message
        );
    }
    // A week's window holds nothing that is a full week old. A longer one
    // does, so there the week has to be full.
    assert!(within(&on, Some(20), Some(6), 7).is_empty());
    for since in [Some(20), None] {
        assert_eq!(codes(&within(&on, since, Some(6), 30)).len(), 1);
    }

    // Started before starts were kept: the oldest record vouches for it.
    assert!(warn(&on, None, Some(8)).is_empty());
    assert_eq!(
        codes(&warn(&on, None, Some(1))),
        ["recording_start_unknown"]
    );
    assert_eq!(codes(&warn(&on, None, None)), ["recording_start_unknown"]);

    let off = status(false, true, &[]);
    assert_eq!(codes(&warn(&off, None, Some(20))), ["recording_off"]);

    let broken = status(true, false, &[("control-plane", false)]);
    assert_eq!(
        codes(&warn(&broken, Some(9), Some(9))),
        ["recording_not_working"]
    );
    let partly = status(true, true, &[("control-plane", true), ("worker-b", false)]);
    let partly = warn(&partly, Some(9), Some(9));
    assert_eq!(codes(&partly), ["node_not_recording"]);
    assert!(partly[0].message.contains("worker-b"));
}

#[test]
fn a_recorded_time_reads_naturally() {
    assert_eq!(length(Duration::minutes(5)), "less than an hour");
    assert_eq!(length(Duration::minutes(61)), "1 hour");
    assert_eq!(length(Duration::hours(30)), "1 day");
    assert_eq!(length(Duration::days(6)), "6 days");
}

#[test]
fn a_host_that_no_hostname_could_be_is_refused() {
    assert!(check_host("api.example.com").is_ok());
    for bad in ["", "a b", "a\nb", "<b>", "x?y=1"] {
        assert!(check_host(bad).is_err(), "{bad:?}");
    }
    assert!(check_host(&"a".repeat(MAX_RECORDED_HOST + 1)).is_err());
}

/// The fixture's workloads are fake sandboxes: rules need a row to point at.
async fn seed_sandbox(f: &Fixture, id: i64) {
    f.db.connection()
        .execute_unprepared(&format!(
            "INSERT INTO sandboxes (id, public_id, name, status, work_dir, timeout_secs, \
                 created_at, last_activity_at, expires_at) \
             VALUES ({id}, 'sbx_{id}', 'box', 'running', '/w', 60, now(), now(), now())"
        ))
        .await
        .expect("seed sandbox");
}

async fn rule_count(f: &Fixture) -> i64 {
    f.db.connection()
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT count(*) AS n FROM network_policy_rules",
        ))
        .await
        .expect("count rules")
        .expect("a row")
        .try_get("", "n")
        .expect("n")
}

pub(crate) async fn service(f: &Fixture) -> EgressProposalService {
    seed_sandbox(f, ON_WORKER).await;
    EgressProposalService::new(
        f.service_with_otel(),
        Arc::new(NetworkPolicyService::new(f.db.connection_arc())),
    )
}

#[tokio::test]
async fn recorded_connections_become_a_list_that_changes_nothing_until_applied() {
    let Some(f) = fixture().await else { return };
    let service = service(&f).await;
    let recording = service.recording.clone();
    recording
        .set_enabled(&f.row(ON_WORKER), true)
        .await
        .unwrap();
    let now = u64::try_from(Utc::now().timestamp_millis()).unwrap();
    let to = |host: &str, peer: &str, outcome| {
        let mut row = record(ON_WORKER, host, outcome);
        row.started_at_ms = now - 60_000;
        row.last_started_at_ms = row.started_at_ms;
        row.peer = Some(peer.parse().unwrap());
        row
    };
    // One record for forty connections in a row counts as forty.
    let mut busy = to("203.0.113.9", "203.0.113.9", ConnectionOutcome::Allowed);
    busy.count = 40;
    let mut old = to("old.example.com", "203.0.113.1", ConnectionOutcome::Allowed);
    old.started_at_ms = now - 10 * 24 * 3_600_000;
    old.last_started_at_ms = old.started_at_ms;
    recording
        .ingest(
            f.worker_a,
            batch(vec![
                to("api.example.com", "203.0.113.7", ConnectionOutcome::Allowed),
                to("api.example.com", "203.0.113.7", ConnectionOutcome::Allowed),
                busy,
                to("bad.example.com", "203.0.113.6", ConnectionOutcome::Refused),
                old,
            ]),
        )
        .await
        .unwrap();

    let subject = crate::tests::workload(ON_WORKER);
    let proposal = service.propose(subject, Some(7)).await.unwrap();
    assert_eq!(
        proposal
            .destinations
            .iter()
            .map(|d| (
                d.host.as_deref(),
                d.address.as_deref(),
                d.port,
                d.connections,
                d.already_allowed
            ))
            .collect::<Vec<_>>(),
        [
            (None, Some("203.0.113.9"), Some(443), 40, false),
            (
                Some("api.example.com"),
                Some("203.0.113.7"),
                Some(443),
                2,
                false
            ),
        ],
        "most used first; refused and older connections are left out"
    );
    assert!(proposal.recording_since.is_some());
    let warned = codes(&proposal.warnings);
    assert!(warned.contains(&"recording_short"), "{warned:?}");
    let unenforced = proposal.warnings.iter().find(|w| w.code == "not_enforced");
    let unenforced = &unenforced.expect("nothing enforces here").message;
    let enforcement = service.policy.effective(subject).await.unwrap().enforcement;
    assert!(
        unenforced.ends_with(&enforcement.reason.expect("a reason")),
        "says what this workload lacks: {unenforced}"
    );
    assert!(warned.contains(&"box_note"), "{warned:?}");
    assert_eq!(rule_count(&f).await, 0, "proposing writes nothing");
    let month = service.propose(subject, None).await.unwrap();
    assert_eq!(
        month.destinations.len(),
        3,
        "30 days includes the older one"
    );

    // The operator takes one of the two.
    let chosen = vec![DestinationToAllow {
        address: "203.0.113.7".parse().unwrap(),
        port: 443,
        host: Some("api.example.com".into()),
    }];
    let applied = service.apply(subject, chosen.clone(), None).await.unwrap();
    assert_eq!((applied.created.len(), applied.already_allowed), (1, 0));
    let rule = &applied.created[0];
    assert_eq!(
        (
            rule.peer_kind.as_str(),
            rule.peer_ref.as_str(),
            rule.port_start,
            rule.port_end,
            rule.action.as_str(),
            rule.origin.as_str()
        ),
        (
            "cidr",
            "203.0.113.7/32",
            Some(443),
            Some(443),
            "allow",
            "operator"
        )
    );
    assert_eq!(
        rule.description.as_deref(),
        Some("Recorded connections to api.example.com")
    );
    let after = service.propose(subject, Some(7)).await.unwrap();
    assert_eq!(
        after.egress_profile, proposal.egress_profile,
        "applying never restricts the workload"
    );
    assert_eq!(
        after
            .destinations
            .iter()
            .map(|d| d.already_allowed)
            .collect::<Vec<_>>(),
        [false, true]
    );

    // The same list again, twice at once, adds nothing.
    let (first, second) = tokio::join!(
        service.apply(subject, chosen.clone(), None),
        service.apply(subject, chosen, None)
    );
    for again in [first.unwrap(), second.unwrap()] {
        assert_eq!((again.created.len(), again.already_allowed), (0, 1));
    }
    assert_eq!(rule_count(&f).await, 1);
}

/// Records from before recording was turned off are listed, and do not vouch
/// for the time since it was turned on again.
#[tokio::test]
async fn an_earlier_recording_does_not_vouch_for_this_one() {
    let Some(f) = fixture().await else { return };
    let service = service(&f).await;
    let recording = service.recording.clone();
    recording
        .set_enabled(&f.row(ON_WORKER), true)
        .await
        .unwrap();
    let now = u64::try_from(Utc::now().timestamp_millis()).unwrap();
    let days_ago = |days: u64| {
        let mut row = record(ON_WORKER, "api.example.com", ConnectionOutcome::Allowed);
        row.started_at_ms = now - days * 24 * 3_600_000;
        row.last_started_at_ms = row.started_at_ms;
        row.peer = Some("203.0.113.7".parse().unwrap());
        row
    };
    recording
        .ingest(f.worker_a, batch(vec![days_ago(20), days_ago(1)]))
        .await
        .unwrap();
    let subject = crate::tests::workload(ON_WORKER);
    let short = |proposal: EgressProposal| {
        assert_eq!(proposal.destinations[0].connections, 2);
        let warning = proposal
            .warnings
            .iter()
            .find(|w| w.code == "recording_short");
        warning.map(|w| w.message.clone())
    };
    for (started, vouched) in [(25, true), (10, false)] {
        f.db.connection()
            .execute_unprepared(&format!(
                "UPDATE egress_recording_changes SET changed_at = now() - interval '{started} days'"
            ))
            .await
            .unwrap();
        let warning = short(service.propose(subject, None).await.unwrap());
        assert_eq!(warning.is_none(), vouched, "{started} days: {warning:?}");
        if let Some(message) = warning {
            assert!(message.contains("1 day ago"), "{message}");
        }
    }
}

/// Every spelling of a destination counts towards its place in the list,
/// which is cut after the most used.
#[tokio::test]
async fn spellings_of_one_destination_are_counted_together_before_the_list_is_cut() {
    let Some(f) = fixture().await else { return };
    let service = service(&f).await;
    let recording = service.recording.clone();
    recording
        .set_enabled(&f.row(ON_WORKER), true)
        .await
        .unwrap();
    let now = u64::try_from(Utc::now().timestamp_millis()).unwrap();
    let to = |host: &str, peer: &str, count| {
        let mut row = record(ON_WORKER, host, ConnectionOutcome::Allowed);
        row.started_at_ms = now - 60_000;
        row.last_started_at_ms = row.started_at_ms;
        row.peer = Some(peer.parse().unwrap());
        row.count = count;
        row
    };
    recording
        .ingest(
            f.worker_a,
            batch(vec![
                to("203.0.113.9", "203.0.113.9", 3),
                to("::ffff:203.0.113.9", "::ffff:203.0.113.9", 3),
                to("api.example.com", "203.0.113.7", 5),
                to("2001:db8::7", "2001:db8::7", 1),
            ]),
        )
        .await
        .unwrap();
    let store = recording.store.as_ref().expect("a store");
    let first = |limit| {
        store.destinations(LogDestinationQuery {
            workload: crate::tests::workload(ON_WORKER),
            start_time: Utc::now() - Duration::days(1),
            limit,
        })
    };
    let listed = |rows: Vec<LogDestination>| {
        rows.into_iter()
            .map(|row| (row.host, row.address.unwrap(), row.connections))
            .collect::<Vec<_>>()
    };
    let merged = (None, "203.0.113.9".to_string(), 6);
    assert_eq!(
        listed(first(1).await.unwrap()),
        std::slice::from_ref(&merged)
    );
    assert_eq!(
        listed(first(10).await.unwrap()),
        [
            merged,
            (
                Some("api.example.com".to_string()),
                "203.0.113.7".to_string(),
                5
            ),
            (None, "2001:db8::7".to_string(), 1),
        ]
    );
}

#[tokio::test]
async fn one_bad_destination_applies_none() {
    let Some(f) = fixture().await else { return };
    let service = service(&f).await;
    let subject = crate::tests::workload(ON_WORKER);
    let destination = |port: u16, host: &str| DestinationToAllow {
        address: "203.0.113.7".parse().unwrap(),
        port,
        host: Some(host.to_string()),
    };
    for chosen in [
        vec![],
        vec![
            destination(443, "a.example.com"),
            destination(0, "b.example.com"),
        ],
        vec![destination(443, "a.example.com"), destination(443, "b\nc")],
        vec![destination(443, "a.example.com"); MAX_APPLIED + 1],
    ] {
        let error = service.apply(subject, chosen, None).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains(&crate::tests::public_id(ON_WORKER)),
            "names the workload: {error}"
        );
    }
    assert_eq!(rule_count(&f).await, 0);
}

#[tokio::test]
async fn an_unknown_workload_and_an_unrecorded_kind_are_refused() {
    let Some(f) = fixture().await else { return };
    let service = service(&f).await;
    assert!(matches!(
        service
            .propose(crate::tests::workload(999_999), None)
            .await
            .unwrap_err(),
        EgressRecordingError::NotFound { id, .. } if id == "999999"
    ));
    assert!(matches!(
        service
            .propose(WorkloadRef::new(WorkloadKind::Service, 1), None)
            .await
            .unwrap_err(),
        EgressRecordingError::KindNotRecorded { .. }
    ));
    *f.adapter.no_address_rules.lock().unwrap() = true;
    assert!(matches!(
        service
            .propose(crate::tests::workload(ON_WORKER), None)
            .await
            .unwrap_err(),
        EgressRecordingError::NoAddressRules { .. }
    ));
}

/// The start follows the switch whoever writes it, also a release that knows
/// nothing of it, and is unknown when it was on before starts were kept.
#[tokio::test]
async fn the_start_of_recording_is_known_only_while_it_matches_the_switch() {
    let Some(f) = fixture().await else { return };
    let service = service(&f).await;
    let recording = &service.recording;
    let since = || async { recording.recording_since(&f.row(ON_WORKER)).await.unwrap() };
    assert_eq!(since().await, None);
    recording
        .set_enabled(&f.row(ON_WORKER), true)
        .await
        .unwrap();
    let started = since().await.expect("a start");
    recording
        .set_enabled(&f.row(ON_WORKER), true)
        .await
        .unwrap();
    assert_eq!(since().await, Some(started), "no change, same start");
    recording
        .set_enabled(&f.row(ON_WORKER), false)
        .await
        .unwrap();
    assert_eq!(since().await, None);
    recording
        .set_enabled(&f.row(ON_WORKER), true)
        .await
        .unwrap();
    let again = since().await.expect("a new start");
    assert!(again > started);

    // Off and on again without this service.
    write_switch(f.db.connection(), ON_WORKER, false).await;
    write_switch(f.db.connection(), ON_WORKER, true).await;
    assert!(since().await.expect("the start of that") > again);

    f.db.connection()
        .execute_unprepared("DELETE FROM egress_recording_changes")
        .await
        .unwrap();
    assert_eq!(since().await, None, "on before starts were kept");
}
