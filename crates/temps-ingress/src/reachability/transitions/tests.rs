// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use crate::reachability::model::{
    AddressSource, Audience, InternalReach, InternalState, PrivateDns,
};
use sea_orm::{MockDatabase, MockExecResult, Value};
use std::sync::atomic::{AtomicUsize, Ordering};

fn address(name: &str, state: ReachState, nothing_set_up: bool) -> AddressReachability {
    AddressReachability {
        address: name.to_string(),
        audience: Audience::Public,
        source: AddressSource::CustomDomain,
        custom_domain_id: None,
        way_in: (state == ReachState::Reachable).then(|| "direct:control-plane".to_string()),
        state,
        reason: format!("{name} is {state:?}"),
        action: None,
        network: None,
        nothing_set_up,
        findings: Vec::new(),
        private_dns: None,
        internal: None,
        extent: None,
        lost_internet_at: None,
    }
}

fn reachable(name: &str) -> AddressReachability {
    address(name, ReachState::Reachable, false)
}

fn broken(name: &str) -> AddressReachability {
    address(name, ReachState::NotReachable, false)
}

/// A local name, or an address nothing was ever set up for.
fn never_set_up(name: &str) -> AddressReachability {
    address(name, ReachState::NotReachable, true)
}

/// An address DNS points inside a network, with what opening it from this
/// server found.
fn inside(name: &str, opens: bool) -> AddressReachability {
    let mut inside = address(
        name,
        if opens {
            ReachState::Unknown
        } else {
            ReachState::NotReachable
        },
        false,
    );
    inside.private_dns = Some(PrivateDns {
        ranges: vec!["192.168.0.0/16".to_string()],
    });
    inside.internal = Some(InternalReach {
        state: if opens {
            InternalState::Reachable
        } else {
            InternalState::NotReachable
        },
        extent: Some(ReachExtent::Network),
        url: opens.then(|| format!("http://{name}/")),
        reason: String::new(),
        action: None,
    });
    inside
}

/// A `localho.st` address that opens on the computer Temps runs on.
fn opens_on_this_computer(name: &str) -> AddressReachability {
    let mut local = never_set_up(name);
    local.internal = Some(InternalReach {
        state: InternalState::Reachable,
        extent: Some(ReachExtent::ThisComputer),
        url: Some(format!("http://{name}:8080/")),
        reason: String::new(),
        action: None,
    });
    local
}

/// A custom hostname at the server's own loopback, where it does not open or
/// was not asked.
fn silent_on_this_computer(name: &str, state: InternalState) -> AddressReachability {
    let mut local = broken(name);
    local.internal = Some(InternalReach {
        state,
        extent: Some(ReachExtent::ThisComputer),
        url: None,
        reason: String::new(),
        action: None,
    });
    local
}

fn scope() -> TransitionScope {
    TransitionScope {
        project_id: 3,
        project_slug: "shop".to_string(),
        environment_id: 7,
        environment_name: "production".to_string(),
        deployment_id: Some(11),
        deployed: true,
        gathered_at: Instant::now(),
    }
}

/// What a judgment of a deployed environment says.
fn judged(addresses: &[AddressReachability]) -> BTreeMap<String, Seen> {
    seen(addresses, true)
}

// ── The summary ─────────────────────────────────────────────────────

#[test]
fn the_summary_counts_the_addresses_visitors_could_use() {
    assert_eq!(summarize(&[]), None);

    let all =
        summarize(&[reachable("a.example.com"), reachable("b.example.com")]).expect("a summary");
    assert_eq!(all.state, ReachSummaryState::Reachable);
    assert_eq!((all.reachable, all.total), (2, 2));
    assert_eq!(all.reason, None);

    let some =
        summarize(&[reachable("a.example.com"), broken("b.example.com")]).expect("a summary");
    assert_eq!(some.state, ReachSummaryState::PartlyReachable);
    assert_eq!((some.reachable, some.total), (1, 2));
    assert_eq!(
        some.reason.as_deref(),
        Some("b.example.com is NotReachable")
    );

    let none = summarize(&[broken("a.example.com")]).expect("a summary");
    assert_eq!(none.state, ReachSummaryState::NotReachable);
    assert_eq!((none.reachable, none.total), (0, 1));
}

#[test]
fn an_app_with_only_a_local_address_is_local_only_not_broken() {
    let local = summarize(&[never_set_up("shop-production.localho.st")]).expect("a summary");
    assert_eq!(local.state, ReachSummaryState::LocalOnly);
    assert_eq!((local.reachable, local.total), (0, 1));
    assert!(local.reason.is_some());
}

#[test]
fn a_local_address_is_left_out_once_there_is_another() {
    let summary = summarize(&[
        never_set_up("shop-production.localho.st"),
        reachable("shop.example.com"),
    ])
    .expect("a summary");
    assert_eq!(summary.state, ReachSummaryState::Reachable);
    assert_eq!((summary.reachable, summary.total), (1, 1));
}

#[test]
fn an_address_still_being_checked_is_unknown_not_broken() {
    let summary =
        summarize(&[address("a.example.com", ReachState::Checking, false)]).expect("a summary");
    assert_eq!(summary.state, ReachSummaryState::Unknown);
    // One is settled as broken and the other is not settled: "no address
    // is reachable" is not said yet, and the reason is the broken one's.
    let summary = summarize(&[
        address("a.example.com", ReachState::Unknown, false),
        broken("b.example.com"),
    ])
    .expect("a summary");
    assert_eq!(summary.state, ReachSummaryState::Unknown);
    assert_eq!((summary.reachable, summary.total), (0, 2));
    assert_eq!(
        summary.reason.as_deref(),
        Some("b.example.com is NotReachable")
    );
    // Both settled as broken: now it is.
    let summary =
        summarize(&[broken("a.example.com"), broken("b.example.com")]).expect("a summary");
    assert_eq!(summary.state, ReachSummaryState::NotReachable);
}

/// `state` keeps its meaning for older readers; who can open the app is said
/// beside it, and being open from the internet is a fact of its own.
#[test]
fn the_summary_says_who_can_open_it() {
    let lan = summarize(&[
        never_set_up("shop-production.localho.st"),
        inside("shop.internal.example", true),
    ])
    .expect("a summary");
    assert_eq!(lan.state, ReachSummaryState::Unknown);
    assert_eq!((lan.reachable, lan.internal, lan.total), (0, 1, 1));
    assert_eq!(lan.extent, Some(ReachExtent::Network));

    let local = summarize(&[opens_on_this_computer("shop.localho.st")]).expect("a summary");
    assert_eq!(local.state, ReachSummaryState::LocalOnly);
    assert_eq!((local.reachable, local.internal, local.total), (0, 1, 1));
    assert_eq!(local.extent, Some(ReachExtent::ThisComputer));

    // A public address beside one that is only internal: nothing is broken.
    let both = summarize(&[
        reachable("shop.example.com"),
        inside("shop.internal.example", true),
    ])
    .expect("a summary");
    assert_eq!(both.state, ReachSummaryState::PartlyReachable);
    assert_eq!((both.reachable, both.internal, both.total), (1, 1, 2));
    assert_eq!(both.extent, Some(ReachExtent::Internet));

    // The public one broke and the internal one works: both are said.
    let broke = summarize(&[
        broken("shop.example.com"),
        inside("shop.internal.example", true),
    ])
    .expect("a summary");
    assert_eq!((broke.reachable, broke.internal, broke.total), (0, 1, 2));
    assert_eq!(broke.extent, Some(ReachExtent::Network));
    assert_eq!(
        broke.reason.as_deref(),
        Some("shop.example.com is NotReachable")
    );

    let none = summarize(&[inside("shop.internal.example", false)]).expect("a summary");
    assert_eq!(none.state, ReachSummaryState::NotReachable);
    assert_eq!((none.internal, none.extent), (0, None));
}

// ── What a judgment changes ─────────────────────────────────────────

fn recorded(rows: &[(&str, Option<bool>, bool)]) -> BTreeMap<String, Recorded> {
    rows.iter()
        .map(|(address, from, reachable)| {
            (
                address.to_string(),
                Recorded {
                    from: *from,
                    reachable: *reachable,
                    extent: reachable.then_some(ReachExtent::Internet),
                },
            )
        })
        .collect()
}

#[test]
fn only_addresses_with_a_way_in_are_recorded() {
    let seen = judged(&[
        reachable("a.example.com"),
        never_set_up("shop-production.localho.st"),
        address("c.example.com", ReachState::Checking, false),
    ]);
    assert!(matches!(
        seen.get("a.example.com"),
        Some(Seen::Settled {
            reachable: true,
            ..
        })
    ));
    assert_eq!(seen.get("c.example.com"), Some(&Seen::Undecided));
    assert!(matches!(
        seen.get("shop-production.localho.st"),
        Some(Seen::NothingSetUp { .. })
    ));
    // Nothing was ever recorded for the local address, so nothing is
    // written for it: only the one with a way in.
    let plan = plan(&BTreeMap::new(), &seen, |_| true);
    assert_eq!(plan.changes.len(), 1);
    assert_eq!(plan.changes[0].address, "a.example.com");
    assert!(plan.forget.is_empty());
}

/// A generated host whose DNS record goes away reads, on its own, like
/// an address nothing was set up for. It was reachable, so it broke.
#[test]
fn an_address_that_was_reachable_and_now_looks_never_set_up_broke() {
    let before = recorded(&[("shop.preview.example.com", None, true)]);
    let judgment = judged(&[never_set_up("shop.preview.example.com")]);

    let first = plan(&before, &judgment, |_| false);
    assert!(first.forget.is_empty(), "it is not forgotten");
    assert_eq!(
        first.unconfirmed,
        vec!["shop.preview.example.com".to_string()]
    );

    let second = plan(&before, &judgment, |_| true);
    assert_eq!(second.changes.len(), 1);
    assert_eq!(second.changes[0].from, Some(true));
    assert!(!second.changes[0].reachable);
    assert!(matches!(second.episode, Episode::Opened { .. }));

    // It stays recorded as broken while it looks that way, and closes
    // when it is reachable again.
    let third = plan(&second.after, &judgment, |_| true);
    assert!(third.changes.is_empty());
    assert!(third.forget.is_empty());
    let back = plan(
        &second.after,
        &judged(&[reachable("shop.preview.example.com")]),
        |_| true,
    );
    assert_eq!(back.episode, Episode::Closed);
}

/// With nothing deployed there is no route to judge: the addresses are
/// forgotten and their alarm closes, instead of a route alarm for an
/// environment that was taken down.
#[test]
fn an_environment_with_nothing_deployed_forgets_its_addresses() {
    let before = recorded(&[
        ("a.example.com", Some(true), false),
        ("b.example.com", None, true),
    ]);
    let undeployed = seen(
        &[never_set_up("a.example.com"), never_set_up("b.example.com")],
        false,
    );
    assert!(undeployed.is_empty());
    let plan = plan(&before, &undeployed, |_| true);
    assert!(plan.changes.is_empty());
    assert_eq!(plan.forget.len(), 2);
    assert_eq!(plan.episode, Episode::Closed);
}

#[test]
fn the_alarm_the_recorded_state_asks_for() {
    let judgment = judged(&[broken("a.example.com"), reachable("b.example.com")]);
    // Something that was reachable is broken: an alarm, with the reason
    // the judgment gave.
    assert_eq!(
        standing(
            &recorded(&[
                ("a.example.com", Some(true), false),
                ("b.example.com", None, true),
            ]),
            &judgment,
        ),
        Episode::Opened {
            address: "a.example.com".to_string(),
            reason: "a.example.com is NotReachable".to_string(),
            another_is_reachable: true,
        }
    );
    // Never reachable is a setup to finish, not an outage.
    assert_eq!(
        standing(&recorded(&[("a.example.com", None, false)]), &judgment),
        Episode::Closed
    );
    assert_eq!(standing(&BTreeMap::new(), &judgment), Episode::Closed);
}

/// An alarm asked for again tells what was lost: the internet only for an
/// address that was open from it, or whose row is older than the extent.
#[test]
fn an_alarm_asked_for_again_says_the_internet_only_when_that_was_lost() {
    let judgment = judged(&[inside("a.example.com", false)]);
    for (extent, for_the_internet) in [
        (Some(ReachExtent::Internet), true),
        (None, true),
        (Some(ReachExtent::Network), false),
        (Some(ReachExtent::ThisComputer), false),
    ] {
        let broken = BTreeMap::from([(
            "a.example.com".to_string(),
            Recorded {
                from: Some(true),
                reachable: false,
                extent,
            },
        )]);
        let Episode::Opened { reason, .. } = standing(&broken, &judgment) else {
            panic!("{extent:?}: a break has its alarm");
        };
        assert_eq!(
            reason.contains("was open from the internet"),
            for_the_internet,
            "{extent:?}: {reason}"
        );
    }
}

#[test]
fn the_first_judgment_is_recorded_and_raises_nothing() {
    let plan = plan(
        &BTreeMap::new(),
        &judged(&[reachable("a.example.com"), broken("b.example.com")]),
        |_| false,
    );
    assert_eq!(plan.changes.len(), 2);
    assert!(plan.changes.iter().all(|change| change.from.is_none()));
    // Not reachable from the start is a setup still to finish, not a
    // route that broke.
    assert_eq!(plan.episode, Episode::Unchanged);
}

#[test]
fn a_break_waits_for_confirmation_then_opens_the_episode_once() {
    let before = recorded(&[("a.example.com", None, true)]);
    let judgment = judged(&[broken("a.example.com")]);

    let first = plan(&before, &judgment, |_| false);
    assert!(first.changes.is_empty());
    assert_eq!(first.unconfirmed, vec!["a.example.com".to_string()]);
    assert_eq!(first.episode, Episode::Unchanged);
    assert_eq!(first.after, before);

    let second = plan(&before, &judgment, |_| true);
    assert_eq!(second.changes.len(), 1);
    assert_eq!(second.changes[0].from, Some(true));
    assert!(!second.changes[0].reachable);
    assert_eq!(
        second.episode,
        Episode::Opened {
            address: "a.example.com".to_string(),
            reason: "a.example.com is NotReachable".to_string(),
            another_is_reachable: false,
        }
    );

    // The same judgment again changes nothing: no second row, no second
    // alarm.
    let third = plan(&second.after, &judgment, |_| true);
    assert!(third.changes.is_empty());
    assert_eq!(third.episode, Episode::Unchanged);
}

#[test]
fn a_second_address_breaking_does_not_open_a_second_episode() {
    let before = recorded(&[
        ("a.example.com", Some(true), false),
        ("b.example.com", None, true),
    ]);
    let plan = plan(
        &before,
        &judged(&[broken("a.example.com"), broken("b.example.com")]),
        |_| true,
    );
    assert_eq!(plan.changes.len(), 1);
    assert_eq!(plan.episode, Episode::Unchanged);
}

#[test]
fn the_episode_closes_when_every_broken_address_is_back_or_gone() {
    let before = recorded(&[
        ("a.example.com", Some(true), false),
        ("b.example.com", Some(true), false),
    ]);
    // One is back: still open.
    let one_back = plan(
        &before,
        &judged(&[reachable("a.example.com"), broken("b.example.com")]),
        |_| true,
    );
    assert_eq!(one_back.episode, Episode::Unchanged);
    // The other was removed from the environment: nothing is broken.
    let gone = plan(
        &one_back.after,
        &judged(&[reachable("a.example.com")]),
        |_| true,
    );
    assert_eq!(gone.forget, vec!["b.example.com".to_string()]);
    assert_eq!(gone.episode, Episode::Closed);
    assert!(!gone.after.contains_key("b.example.com"));
}

#[test]
fn a_judgment_temps_cannot_make_keeps_what_is_recorded() {
    let before = recorded(&[("a.example.com", None, true)]);
    let plan = plan(
        &before,
        &judged(&[address("a.example.com", ReachState::Unknown, false)]),
        |_| true,
    );
    assert!(plan.changes.is_empty());
    assert!(plan.forget.is_empty());
    assert_eq!(plan.episode, Episode::Unchanged);
    assert_eq!(plan.after, before);
}

/// An app that was only ever internal is not recorded, so it raises no
/// alarm and is no outage, whether it opens on its network or not.
#[test]
fn an_address_that_was_only_ever_internal_is_not_recorded() {
    for address in [
        inside("a.example.com", true),
        inside("a.example.com", false),
        opens_on_this_computer("a.localho.st"),
        silent_on_this_computer("a.example.com", InternalState::NotReachable),
        silent_on_this_computer("a.example.com", InternalState::NotChecked),
    ] {
        let plan = plan(&BTreeMap::new(), &judged(&[address]), |_| true);
        assert!(plan.changes.is_empty());
        assert_eq!(plan.episode, Episode::Unchanged);
    }
}

/// It was open from the internet and DNS now points it inside: its visitors
/// are locked out, so it is a break even while it opens on the network.
#[test]
fn a_public_address_moved_inside_breaks_even_while_it_opens_there() {
    for moved in [
        inside("a.example.com", true),
        inside("a.example.com", false),
        silent_on_this_computer("a.example.com", InternalState::NotReachable),
    ] {
        let before = recorded(&[("a.example.com", None, true)]);
        let judgment = judged(&[moved]);
        let first = plan(&before, &judgment, |_| false);
        assert!(first.changes.is_empty(), "a break is confirmed first");
        assert_eq!(first.unconfirmed, vec!["a.example.com".to_string()]);

        let second = plan(&before, &judgment, |_| true);
        assert_eq!(second.changes.len(), 1);
        assert!(matches!(
            &second.episode,
            Episode::Opened { reason, .. }
                if reason.starts_with("a.example.com was open from the internet")
        ));
        // Still inside: the alarm stands, there is no recovery, and a
        // restart asks for the same alarm.
        let third = plan(&second.after, &judgment, |_| true);
        assert_eq!(third.episode, Episode::Unchanged);
        assert!(third.forget.is_empty() && third.changes.is_empty());
        assert!(matches!(
            standing(&second.after, &judgment),
            Episode::Opened { .. }
        ));
        // Public again: it recovers.
        let back = plan(
            &second.after,
            &judged(&[reachable("a.example.com")]),
            |_| true,
        );
        assert_eq!(back.episode, Episode::Closed);
    }
}

/// The public address of an app breaks while its internal one works: the
/// alarm is raised, and the internal address does not count as "another
/// address is reachable".
#[test]
fn a_public_break_is_raised_while_the_internal_address_works() {
    let plan = plan(
        &recorded(&[("a.example.com", None, true)]),
        &judged(&[broken("a.example.com"), inside("a.internal.example", true)]),
        |_| true,
    );
    assert_eq!(
        plan.episode,
        Episode::Opened {
            address: "a.example.com".to_string(),
            reason: "a.example.com is NotReachable".to_string(),
            another_is_reachable: false,
        }
    );
}

/// What an earlier version recorded says nothing about the internet. An
/// upgrade raises no alarm from it and closes none.
#[test]
fn rows_from_before_the_extent_was_recorded_raise_and_close_nothing() {
    let old = |from: Option<bool>, reachable: bool| {
        BTreeMap::from([(
            "a.example.com".to_string(),
            Recorded {
                from,
                reachable,
                extent: None,
            },
        )])
    };
    let judgment = judged(&[inside("a.example.com", true)]);
    // Reachable once, moved inside at some time before the upgrade.
    let moved = plan(&old(None, true), &judgment, |_| true);
    assert_eq!(moved.episode, Episode::Unchanged);
    assert!(moved.changes.is_empty() && moved.forget.is_empty() && moved.mark.is_empty());
    // A real break stays one.
    let broke = plan(&old(Some(true), false), &judgment, |_| true);
    assert_eq!(broke.episode, Episode::Unchanged);
    assert!(broke.forget.is_empty());
    // Recorded as not reachable only for being private: forgotten, so a
    // status page stops counting it. Only once it is seen to open.
    let private = plan(&old(None, false), &judgment, |_| true);
    assert_eq!(private.forget, vec!["a.example.com".to_string()]);
    assert_eq!(private.episode, Episode::Unchanged);
    let closed_inside = judged(&[inside("a.example.com", false)]);
    assert!(plan(&old(None, false), &closed_inside, |_| true)
        .forget
        .is_empty());
    // Judged open from the internet: the row is marked, nothing changed.
    let marked = plan(
        &old(None, true),
        &judged(&[reachable("a.example.com")]),
        |_| true,
    );
    assert_eq!(
        marked.mark,
        vec![("a.example.com".to_string(), ReachExtent::Internet)]
    );
    assert!(marked.changes.is_empty());
    let after_mark = plan(&marked.after, &judgment, |_| true);
    assert!(matches!(after_mark.episode, Episode::Opened { .. }));
}

/// An address that broke while it was open on a network only lost no
/// internet: once it opens inside for everyone, its outage is over.
#[test]
fn a_break_remembers_who_the_address_was_open_to() {
    let open_to = |extent| {
        BTreeMap::from([(
            "a.example.com".to_string(),
            Recorded {
                from: None,
                reachable: true,
                extent: Some(extent),
            },
        )])
    };
    let broken = judged(&[broken("a.example.com")]);
    let opens_inside = judged(&[inside("a.example.com", true)]);

    let network = plan(&open_to(ReachExtent::Network), &broken, |_| true);
    assert_eq!(network.changes[0].extent, Some(ReachExtent::Network));
    let back = plan(&network.after, &opens_inside, |_| true);
    assert_eq!(back.forget, vec!["a.example.com".to_string()]);
    assert_eq!(back.episode, Episode::Closed);

    let internet = plan(&open_to(ReachExtent::Internet), &broken, |_| true);
    assert_eq!(internet.changes[0].extent, Some(ReachExtent::Internet));
    let still = plan(&internet.after, &opens_inside, |_| true);
    assert!(still.forget.is_empty());
    assert_eq!(still.episode, Episode::Unchanged);
}

/// An address made private on purpose is reachable for its audience, and is
/// not later mistaken for one that was public.
#[test]
fn an_address_made_private_is_no_longer_a_public_one() {
    let mut private = reachable("a.example.com");
    private.audience = Audience::Private;
    let plan = plan(
        &recorded(&[("a.example.com", None, true)]),
        &judged(&[private]),
        |_| true,
    );
    assert_eq!(
        plan.mark,
        vec![("a.example.com".to_string(), ReachExtent::Network)]
    );
    assert_eq!(plan.episode, Episode::Unchanged);
}

#[test]
fn another_reachable_address_makes_the_alarm_a_warning() {
    let warning = alarm_request(&scope(), "a.example.com", "No DNS record.", true);
    assert_eq!(warning.severity, AlarmSeverity::Warning);
    assert_eq!(warning.alarm_type, AlarmType::AddressUnreachable);
    assert_eq!(warning.environment_id, Some(7));
    assert_eq!(warning.deployment_id, Some(11));
    assert_eq!(warning.title, "a.example.com is not reachable");
    assert!(warning.message.contains("shop / production"));
    assert!(warning.message.contains("No DNS record."));

    let critical = alarm_request(&scope(), "a.example.com", "No DNS record.", false);
    assert_eq!(critical.severity, AlarmSeverity::Critical);
    assert_eq!(
        critical.metadata.as_ref().and_then(|m| m.get("episode")),
        Some(&serde_json::json!("reachability:7"))
    );
}

// ── The recorder ────────────────────────────────────────────────────

/// The alarm store as the recorder needs it: at most one open alarm per
/// environment, so asking twice for the same outage raises one.
#[derive(Default)]
struct StoredAlarms {
    open: std::sync::atomic::AtomicBool,
    raised: AtomicUsize,
    resolved: AtomicUsize,
    /// Calls that fail before anything is stored.
    failures: AtomicUsize,
    /// Opens the alarm cooldown holds back.
    held_back: AtomicUsize,
    /// Every call to open, whatever came of it.
    asked: AtomicUsize,
    /// The next open takes a while to answer.
    slow: std::sync::atomic::AtomicBool,
    /// Held by a test to keep an open from answering.
    busy: tokio::sync::Mutex<()>,
    /// Times the alarms of deleted environments were asked to be closed.
    swept: AtomicUsize,
    /// The environment was restored after it was deleted.
    restored: std::sync::atomic::AtomicBool,
}

impl StoredAlarms {
    /// The store of a server whose alarm for the outage is already open.
    fn already_open() -> Self {
        let alarms = Self::default();
        alarms.open.store(true, Ordering::SeqCst);
        alarms
    }

    fn raised(&self) -> usize {
        self.raised.load(Ordering::SeqCst)
    }

    fn resolved(&self) -> usize {
        self.resolved.load(Ordering::SeqCst)
    }

    /// Use one of what `counter` has left, if it has any.
    fn take(counter: &AtomicUsize) -> bool {
        let mut left = counter.load(Ordering::SeqCst);
        while left > 0 {
            match counter.compare_exchange(left, left - 1, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => return true,
                Err(now) => left = now,
            }
        }
        false
    }

    fn failure(&self, scope: &TransitionScope) -> TransitionError {
        TransitionError::CloseAlarm {
            project_id: scope.project_id,
            environment_id: scope.environment_id,
            source: AlarmError::Database {
                operation: "closing the alarm".to_string(),
                reason: "connection reset".to_string(),
            },
        }
    }
}

#[async_trait]
impl RouteAlarms for StoredAlarms {
    async fn open(
        &self,
        scope: &TransitionScope,
        _address: &str,
        _reason: &str,
        _another_is_reachable: bool,
    ) -> Result<bool, TransitionError> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        drop(self.busy.lock().await);
        if self.slow.swap(false, Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if Self::take(&self.failures) {
            return Err(self.failure(scope));
        }
        if self.open.load(Ordering::SeqCst) {
            return Ok(true);
        }
        if Self::take(&self.held_back) {
            return Ok(false);
        }
        self.open.store(true, Ordering::SeqCst);
        self.raised.fetch_add(1, Ordering::SeqCst);
        Ok(true)
    }

    async fn close(&self, project_id: i32, environment_id: i32) -> Result<(), TransitionError> {
        if Self::take(&self.failures) {
            let scope = TransitionScope {
                project_id,
                environment_id,
                ..scope()
            };
            return Err(self.failure(&scope));
        }
        if self.open.swap(false, Ordering::SeqCst) {
            self.resolved.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }

    async fn close_if_deleted(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<(), TransitionError> {
        // The store closes it only while the environment is still deleted.
        if self.restored.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.close(project_id, environment_id).await
    }

    async fn close_of_deleted_environments(&self) -> Result<usize, TransitionError> {
        self.swept.fetch_add(1, Ordering::SeqCst);
        Ok(usize::from(self.open.swap(false, Ordering::SeqCst)))
    }
}

fn latest_row(from: Option<&str>, state: &str) -> Vec<BTreeMap<&'static str, Value>> {
    vec![BTreeMap::from([
        ("id", Value::from(1_i64)),
        ("address", Value::from("a.example.com")),
        ("from_state", Value::from(from.map(str::to_string))),
        ("state", Value::from(state)),
        (
            "extent",
            Value::from((state == REACHABLE).then(|| "internet".to_string())),
        ),
    ])]
}

fn nothing_recorded() -> Vec<BTreeMap<&'static str, Value>> {
    Vec::new()
}

fn done() -> MockExecResult {
    MockExecResult {
        last_insert_id: 0,
        rows_affected: 1,
    }
}

/// A database that answers the reads of an environment's recorded state
/// with `reads`, in order, and accepts every write.
fn database(reads: Vec<Vec<BTreeMap<&'static str, Value>>>) -> Arc<DatabaseConnection> {
    Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(reads)
            .append_exec_results((0..32).map(|_| done()))
            .into_connection(),
    )
}

fn log_of(db: Arc<DatabaseConnection>) -> String {
    format!(
        "{:?}",
        Arc::try_unwrap(db)
            .expect("one owner")
            .into_transaction_log()
    )
}

fn inserts(log: &str) -> usize {
    log.matches("INSERT INTO reachability_transitions").count()
}

/// Times the recorded state of an environment was read.
fn reads(log: &str) -> usize {
    log.matches("SELECT DISTINCT ON (address)").count()
}

/// Times history beyond the retention was removed.
fn prunes(log: &str) -> usize {
    log.matches("make_interval(days =>").count()
}

/// Reachable, then broken (seen twice), then reachable again, with the
/// same judgment repeated in between as the monitor does every minute:
/// three rows, one alarm raised, one resolved.
#[tokio::test]
async fn a_change_is_written_once_and_the_alarm_raised_once_per_episode() {
    let db = database(vec![
        // 1: first sight, nothing recorded.
        nothing_recorded(),
        // 3: broken, not confirmed yet.
        latest_row(None, REACHABLE),
        // 4: broken again: recorded.
        latest_row(None, REACHABLE),
        // 6: back.
        latest_row(Some(REACHABLE), NOT_REACHABLE),
    ]);
    let alarms = Arc::new(StoredAlarms::default());
    let transitions =
        ReachabilityTransitions::new(db.clone(), alarms.clone()).with_confirm_after(Duration::ZERO);
    let scope = scope();
    let up = [reachable("a.example.com")];
    let down = [broken("a.example.com")];

    transitions.record(&scope, &up).await.expect("1");
    transitions.record(&scope, &up).await.expect("2: unchanged");
    transitions.record(&scope, &down).await.expect("3");
    assert_eq!(alarms.raised(), 0, "not confirmed yet");
    transitions.record(&scope, &down).await.expect("4");
    assert_eq!(alarms.raised(), 1);
    transitions
        .record(&scope, &down)
        .await
        .expect("5: unchanged");
    transitions
        .record(&scope, &down)
        .await
        .expect("5: unchanged");
    assert_eq!(alarms.raised(), 1, "once per episode");
    assert_eq!(alarms.resolved(), 0);
    transitions.record(&scope, &up).await.expect("6");
    transitions.record(&scope, &up).await.expect("7: unchanged");
    assert_eq!(alarms.resolved(), 1);
    assert_eq!(alarms.raised(), 1);

    drop(transitions);
    let log = log_of(db);
    assert_eq!(inserts(&log), 3, "{log}");
    assert_eq!(reads(&log), 4, "an unchanged judgment needs no database");
    assert_eq!(
        prunes(&log),
        1,
        "old history is removed once a day, not at every change: {log}"
    );
}

/// After a restart the memory is empty: the state is read once, and a
/// judgment that agrees with it writes nothing. The alarm that is
/// already open for the outage is not raised a second time.
#[tokio::test]
async fn a_restart_reads_the_recorded_state_and_writes_nothing_new() {
    let db = database(vec![latest_row(Some(REACHABLE), NOT_REACHABLE)]);
    let alarms = Arc::new(StoredAlarms::already_open());
    let transitions = ReachabilityTransitions::new(db.clone(), alarms.clone());
    let down = [broken("a.example.com")];

    transitions.record(&scope(), &down).await.expect("read");
    transitions.record(&scope(), &down).await.expect("memory");
    assert_eq!(alarms.raised(), 0, "already raised");
    assert_eq!(alarms.resolved(), 0);

    drop(transitions);
    let log = log_of(db);
    assert_eq!(inserts(&log), 0, "{log}");
    assert_eq!(reads(&log), 1, "{log}");
}

/// The server stopped after writing the break and before raising its
/// alarm. The row says it broke and no alarm is open: the first judgment
/// after the start raises it.
#[tokio::test]
async fn an_alarm_lost_to_a_restart_is_raised_by_the_next_judgment() {
    let db = database(vec![latest_row(Some(REACHABLE), NOT_REACHABLE)]);
    let alarms = Arc::new(StoredAlarms::default());
    let transitions = ReachabilityTransitions::new(db.clone(), alarms.clone());
    let down = [broken("a.example.com")];

    transitions.record(&scope(), &down).await.expect("read");
    assert_eq!(alarms.raised(), 1);
    transitions.record(&scope(), &down).await.expect("memory");
    assert_eq!(alarms.raised(), 1);
    assert_eq!(inserts(&log_of_after(transitions, db)), 0);
}

/// The other way round: the address recovered, the row says so, and the
/// alarm was left open. The first judgment after the start closes it.
#[tokio::test]
async fn an_alarm_left_open_by_a_restart_is_closed_by_the_next_judgment() {
    let db = database(vec![latest_row(Some(NOT_REACHABLE), REACHABLE)]);
    let alarms = Arc::new(StoredAlarms::already_open());
    let transitions = ReachabilityTransitions::new(db.clone(), alarms.clone());
    let up = [reachable("a.example.com")];

    transitions.record(&scope(), &up).await.expect("read");
    assert_eq!(alarms.resolved(), 1);
    transitions.record(&scope(), &up).await.expect("memory");
    assert_eq!((alarms.raised(), alarms.resolved()), (0, 1));
    assert_eq!(inserts(&log_of_after(transitions, db)), 0);
}

fn log_of_after(transitions: ReachabilityTransitions, db: Arc<DatabaseConnection>) -> String {
    drop(transitions);
    log_of(db)
}

/// Raising the alarm fails after the break was written. The row is not
/// written again, and the alarm is raised by the next judgment instead
/// of never.
#[tokio::test]
async fn an_alarm_that_could_not_be_raised_is_raised_at_the_next_judgment() {
    let db = database(vec![
        latest_row(None, REACHABLE),
        latest_row(None, REACHABLE),
        latest_row(Some(REACHABLE), NOT_REACHABLE),
    ]);
    let alarms = Arc::new(StoredAlarms::default());
    let transitions =
        ReachabilityTransitions::new(db.clone(), alarms.clone()).with_confirm_after(Duration::ZERO);
    let down = [broken("a.example.com")];

    transitions
        .record(&scope(), &down)
        .await
        .expect("suspected");
    alarms.failures.store(1, Ordering::SeqCst);
    transitions
        .record(&scope(), &down)
        .await
        .expect_err("the alarm store failed");
    assert_eq!(alarms.raised(), 0);

    transitions.record(&scope(), &down).await.expect("again");
    assert_eq!(alarms.raised(), 1, "raised once the store answers");
    transitions.record(&scope(), &down).await.expect("memory");
    assert_eq!(alarms.raised(), 1);

    let log = log_of_after(transitions, db);
    assert_eq!(inserts(&log), 1, "the break is written once: {log}");
    assert_eq!(reads(&log), 3, "{log}");
}

/// A second outage minutes after the first is held back by the alarm
/// cooldown. It is asked again at every judgment until an alarm stands,
/// so an outage that lasts is never left without one.
#[tokio::test]
async fn an_alarm_held_back_by_the_cooldown_is_asked_again_until_it_stands() {
    let broke = || latest_row(Some(REACHABLE), NOT_REACHABLE);
    let db = database(vec![
        latest_row(None, REACHABLE),
        latest_row(None, REACHABLE),
        broke(),
        broke(),
    ]);
    let alarms = Arc::new(StoredAlarms::default());
    let transitions =
        ReachabilityTransitions::new(db.clone(), alarms.clone()).with_confirm_after(Duration::ZERO);
    let down = [broken("a.example.com")];

    transitions
        .record(&scope(), &down)
        .await
        .expect("suspected");
    alarms.held_back.store(2, Ordering::SeqCst);
    transitions.record(&scope(), &down).await.expect("recorded");
    transitions
        .record(&scope(), &down)
        .await
        .expect("held back");
    assert_eq!(alarms.raised(), 0, "still inside the cooldown");
    transitions.record(&scope(), &down).await.expect("raised");
    assert_eq!(alarms.raised(), 1);
    transitions.record(&scope(), &down).await.expect("memory");
    assert_eq!(alarms.raised(), 1);

    let log = log_of_after(transitions, db);
    assert_eq!(inserts(&log), 1, "{log}");
    assert_eq!(reads(&log), 4, "{log}");
}

/// An address that recovers while its alarm is held back never raises
/// one: there is nothing left to tell.
#[tokio::test]
async fn an_outage_that_ends_while_its_alarm_is_held_back_raises_nothing() {
    let db = database(vec![
        latest_row(None, REACHABLE),
        latest_row(None, REACHABLE),
        latest_row(Some(REACHABLE), NOT_REACHABLE),
    ]);
    let alarms = Arc::new(StoredAlarms::default());
    let transitions =
        ReachabilityTransitions::new(db.clone(), alarms.clone()).with_confirm_after(Duration::ZERO);
    let down = [broken("a.example.com")];

    transitions
        .record(&scope(), &down)
        .await
        .expect("suspected");
    alarms.held_back.store(8, Ordering::SeqCst);
    transitions.record(&scope(), &down).await.expect("recorded");
    transitions
        .record(&scope(), &[reachable("a.example.com")])
        .await
        .expect("back");
    assert_eq!((alarms.raised(), alarms.resolved()), (0, 0));
    assert_eq!(inserts(&log_of_after(transitions, db)), 2);
}

/// Two judgments of the same outage at the same time (a deployment
/// going live during a monitor check): the second waits for the first,
/// and the alarm store is asked once.
#[tokio::test]
async fn overlapping_judgments_of_one_outage_ask_for_its_alarm_once() {
    let broke = || latest_row(Some(REACHABLE), NOT_REACHABLE);
    let db = database(vec![broke(), broke()]);
    let alarms = Arc::new(StoredAlarms::default());
    alarms.slow.store(true, Ordering::SeqCst);
    let transitions = ReachabilityTransitions::new(db.clone(), alarms.clone());
    let scope = scope();
    let down = [broken("a.example.com")];

    let (first, second) = tokio::join!(
        transitions.record(&scope, &down),
        transitions.record(&scope, &down)
    );
    first.expect("first");
    second.expect("second");

    assert_eq!(alarms.asked.load(Ordering::SeqCst), 1);
    assert_eq!(alarms.raised(), 1);
    assert_eq!(reads(&log_of_after(transitions, db)), 1);
}

/// Nothing judges a deleted environment again, so its alarm is closed when
/// it is deleted. A judgment made from addresses read before the deletion
/// arrives afterwards and is not taken: it would raise the alarm again for
/// an environment that no longer exists. One read afterwards (the
/// environment was restored) is taken as usual.
#[tokio::test]
async fn a_deleted_environment_closes_its_alarm_and_takes_no_judgment_made_before() {
    let db = database(vec![
        // The break, confirmed at once.
        latest_row(None, REACHABLE),
        latest_row(None, REACHABLE),
        // The restored environment, still broken.
        latest_row(Some(REACHABLE), NOT_REACHABLE),
    ]);
    let alarms = Arc::new(StoredAlarms::default());
    let transitions =
        ReachabilityTransitions::new(db.clone(), alarms.clone()).with_confirm_after(Duration::ZERO);
    let down = [broken("a.example.com")];

    let before = scope();
    transitions.record(&before, &down).await.expect("suspected");
    transitions.record(&before, &down).await.expect("recorded");
    assert_eq!(alarms.raised(), 1);
    // Its addresses were read before the deletion; it arrives after it.
    let under_way = scope();

    transitions
        .environment_deleted(before.project_id, before.environment_id)
        .await
        .expect("the alarm is closed");
    assert_eq!(alarms.resolved(), 1);
    assert!(!alarms.open.load(Ordering::SeqCst));

    assert!(
        !transitions
            .record(&under_way, &down)
            .await
            .expect("dropped"),
        "a judgment of the environment as it was before it was deleted is not taken"
    );
    assert_eq!(alarms.raised(), 1, "and raises nothing");

    // Restored: its addresses are read again, and the outage is told again.
    assert!(transitions.record(&scope(), &down).await.expect("taken"));
    assert_eq!(alarms.raised(), 2);

    let log = log_of_after(transitions, db);
    assert_eq!(
        reads(&log),
        3,
        "the dropped judgment read nothing, and what was remembered of the environment went \
         with it: {log}"
    );
}

/// A deletion that arrives while a judgment is raising the alarm waits for
/// it: closed first, the alarm would be raised right after and stay open.
#[tokio::test]
async fn a_deletion_waits_for_the_alarm_being_raised_and_then_closes_it() {
    let db = database(vec![
        latest_row(None, REACHABLE),
        latest_row(None, REACHABLE),
    ]);
    let alarms = Arc::new(StoredAlarms::default());
    let transitions = Arc::new(
        ReachabilityTransitions::new(db, alarms.clone()).with_confirm_after(Duration::ZERO),
    );
    let scope = scope();
    let down = [broken("a.example.com")];
    transitions.record(&scope, &down).await.expect("suspected");

    // The alarm store does not answer yet.
    let busy = alarms.busy.lock().await;
    let raising = tokio::spawn({
        let transitions = transitions.clone();
        let scope = scope.clone();
        let down = down.clone();
        async move { transitions.record(&scope, &down).await }
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while alarms.asked.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the alarm is being raised");
    let deleting = tokio::spawn({
        let transitions = transitions.clone();
        async move {
            transitions
                .environment_deleted(scope.project_id, scope.environment_id)
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(alarms.resolved(), 0, "it waits for its turn");
    assert!(!deleting.is_finished());

    drop(busy);
    raising.await.expect("joined").expect("raised");
    deleting.await.expect("joined").expect("closed");
    assert_eq!(alarms.raised(), 1);
    assert_eq!(alarms.resolved(), 1);
    assert!(
        !alarms.open.load(Ordering::SeqCst),
        "no alarm is left open about the deleted environment"
    );
}

/// Jobs handed to the recorder one by one.
struct Handed(tokio::sync::mpsc::Receiver<temps_core::Job>);

#[async_trait]
impl temps_core::JobReceiver for Handed {
    async fn recv(&mut self) -> Result<temps_core::Job, temps_core::QueueError> {
        self.0
            .recv()
            .await
            .ok_or(temps_core::QueueError::ChannelClosed)
    }
}

/// The recorder listens for deletions: the alarm of an environment deleted
/// while nothing was listening is closed when it starts, and the alarm of
/// one deleted afterwards when its deletion is announced. Other jobs are
/// not its concern.
#[tokio::test]
async fn the_alarm_of_a_deleted_environment_is_closed_when_the_deletion_is_announced() {
    let alarms = Arc::new(StoredAlarms::already_open());
    let transitions = Arc::new(ReachabilityTransitions::new(
        database(vec![]),
        alarms.clone(),
    ));
    let (jobs, handed) = tokio::sync::mpsc::channel(4);
    transitions.follow_deletions(Box::new(Handed(handed)));

    let until = |what: &'static str, done: Box<dyn Fn() -> bool + Send>| async move {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !done() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what}"));
    };
    until(
        "the alarms of deleted environments are closed at the start",
        {
            let alarms = alarms.clone();
            Box::new(move || alarms.swept.load(Ordering::SeqCst) == 1)
        },
    )
    .await;
    assert!(!alarms.open.load(Ordering::SeqCst));

    // A new outage, and then its environment is deleted.
    alarms.open.store(true, Ordering::SeqCst);
    jobs.send(temps_core::Job::EnvironmentCreated(
        temps_core::EnvironmentCreatedJob {
            environment_id: 8,
            environment_name: "staging".to_string(),
            project_id: 3,
            subdomain: "shop-staging".to_string(),
        },
    ))
    .await
    .expect("handed");
    jobs.send(temps_core::Job::EnvironmentDeleted(
        temps_core::EnvironmentDeletedJob {
            environment_id: 7,
            environment_name: "production".to_string(),
            project_id: 3,
        },
    ))
    .await
    .expect("handed");
    until("the alarm of the deleted environment is closed", {
        let alarms = alarms.clone();
        Box::new(move || alarms.resolved() == 1)
    })
    .await;
    assert!(!alarms.open.load(Ordering::SeqCst));
    assert_eq!(alarms.swept.load(Ordering::SeqCst), 1, "only at the start");

    // A project's environments are removed with it, not marked deleted:
    // their alarms are closed once the project is gone.
    alarms.open.store(true, Ordering::SeqCst);
    jobs.send(temps_core::Job::ProjectDeleted(
        temps_core::ProjectDeletedJob {
            project_id: 3,
            project_name: "shop".to_string(),
        },
    ))
    .await
    .expect("handed");
    until(
        "the alarms of the deleted project's environments are closed",
        {
            let alarms = alarms.clone();
            Box::new(move || alarms.swept.load(Ordering::SeqCst) == 2)
        },
    )
    .await;
    assert!(!alarms.open.load(Ordering::SeqCst));
}

/// A deletion can be heard late. When the environment was restored in
/// between and is broken again, the alarm is about the restored
/// environment: it stays open, and nobody is told of a recovery.
#[tokio::test]
async fn a_deletion_heard_after_the_environment_was_restored_leaves_its_alarm() {
    let alarms = Arc::new(StoredAlarms::already_open());
    alarms.restored.store(true, Ordering::SeqCst);
    let transitions = ReachabilityTransitions::new(database(vec![]), alarms.clone());

    transitions
        .environment_deleted(3, 7)
        .await
        .expect("nothing to close");

    assert!(alarms.open.load(Ordering::SeqCst));
    assert_eq!(alarms.resolved(), 0);
}

/// The deployment path gives up on a judgment after a timeout. The alarm
/// it was raising is raised to the end all the same (stopped half way, it
/// could be stored without anyone being told), and the next judgment waits
/// for it instead of raising a second one.
#[tokio::test]
async fn an_alarm_is_raised_to_the_end_when_its_caller_gives_up() {
    let db = database(vec![
        latest_row(None, REACHABLE),
        latest_row(None, REACHABLE),
        latest_row(Some(REACHABLE), NOT_REACHABLE),
    ]);
    let alarms = Arc::new(StoredAlarms::default());
    let transitions =
        ReachabilityTransitions::new(db.clone(), alarms.clone()).with_confirm_after(Duration::ZERO);
    let scope = scope();
    let down = [broken("a.example.com")];

    transitions.record(&scope, &down).await.expect("suspected");
    let busy = alarms.busy.lock().await;
    let dropped = tokio::time::timeout(
        Duration::from_millis(200),
        transitions.record(&scope, &down),
    )
    .await;
    assert!(dropped.is_err(), "the caller gave up on the alarm store");
    assert_eq!(alarms.asked.load(Ordering::SeqCst), 1);
    assert_eq!(alarms.raised(), 0, "the alarm store has not answered yet");
    drop(busy);
    // The alarm the caller gave up on is raised all the same, by the call
    // that was under way and not by a later judgment.
    tokio::time::timeout(Duration::from_secs(5), async {
        while alarms.raised() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the alarm that was being raised is raised to the end");
    assert_eq!(alarms.asked.load(Ordering::SeqCst), 1);

    // The next judgment finds it standing.
    transitions.record(&scope, &down).await.expect("again");
    assert_eq!(alarms.raised(), 1);
    assert_eq!(alarms.asked.load(Ordering::SeqCst), 2);
    transitions.record(&scope, &down).await.expect("memory");
    assert_eq!(alarms.asked.load(Ordering::SeqCst), 2);

    let log = log_of_after(transitions, db);
    assert_eq!(inserts(&log), 1, "the break is written once: {log}");
}

/// Statements the mock database answers before the write of the recovery in
/// [`a_recovery_written_without_an_answer_still_closes_the_alarm`]: the
/// lock and the row of the first judgment and the removal of old history
/// after it, the lock of the suspected break, the lock and the row of the
/// confirmed one, and the lock of the recovery.
const EXECS_BEFORE_THE_RECOVERY: usize = 7;

fn rows(addresses: &[&str]) -> Vec<BTreeMap<&'static str, Value>> {
    addresses
        .iter()
        .map(|address| {
            BTreeMap::from([
                ("id", Value::from(1_i64)),
                ("address", Value::from(*address)),
                ("from_state", Value::from(None::<String>)),
                ("state", Value::from(REACHABLE)),
                ("extent", Value::from("internet")),
            ])
        })
        .collect()
}

/// Times the rows of an address that left its environment were removed.
fn forgotten(log: &str) -> usize {
    log.matches("WHERE environment_id = $1 AND address = $2")
        .count()
}

/// A check that read the environment's addresses before a domain was added
/// can finish after a check that read them later. It does not know the new
/// address, and must not take it for a removed one. A newer reading without
/// the address still removes it.
#[tokio::test]
async fn a_judgment_made_from_an_older_reading_does_not_forget_a_newer_address() {
    let db = database(vec![
        nothing_recorded(),
        rows(&["a.example.com", "b.example.com"]),
    ]);
    let transitions = ReachabilityTransitions::new(db.clone(), Arc::new(StoredAlarms::default()));
    let older = scope();
    let newer = TransitionScope {
        gathered_at: older.gathered_at + Duration::from_millis(5),
        ..scope()
    };
    let before = [reachable("a.example.com")];
    let after = [reachable("a.example.com"), reachable("b.example.com")];

    transitions.record(&newer, &after).await.expect("newer");
    transitions.record(&older, &before).await.expect("older");
    {
        let memory = transitions.memory.lock().expect("memory");
        let (_, last) = memory.last.get(&7).expect("remembered");
        assert!(last.contains_key("b.example.com"), "{last:?}");
    }
    // The domain was removed, and a check that read the addresses after
    // that says so.
    let newest = TransitionScope {
        gathered_at: Instant::now() + Duration::from_millis(10),
        ..scope()
    };
    transitions.record(&newest, &before).await.expect("newest");

    let log = log_of_after(transitions, db);
    assert_eq!(reads(&log), 2, "the older judgment read nothing: {log}");
    assert_eq!(inserts(&log), 2, "{log}");
    assert_eq!(forgotten(&log), 1, "only the newest reading removes: {log}");
}

/// Two checks can read the addresses in one order and be written in the
/// other. The first reads late, after a domain was added, and is written
/// first; the second read the old list a moment earlier, although it began
/// later. The second does not know the new address and may not forget it:
/// only a check that read the list after the last one was written can say
/// an address is gone.
#[tokio::test]
async fn a_judgment_that_read_the_addresses_before_the_last_write_forgets_nothing() {
    let db = database(vec![
        nothing_recorded(),
        rows(&["a.example.com", "b.example.com"]),
        rows(&["a.example.com", "b.example.com"]),
    ]);
    let transitions = ReachabilityTransitions::new(db.clone(), Arc::new(StoredAlarms::default()));
    let first = scope();
    // Began after the first, and read the list before the first was
    // written.
    let second = TransitionScope {
        gathered_at: first.gathered_at + Duration::from_nanos(1),
        ..scope()
    };
    std::thread::sleep(Duration::from_millis(2));
    let before = [reachable("a.example.com")];
    let after = [reachable("a.example.com"), reachable("b.example.com")];

    transitions.record(&first, &after).await.expect("first");
    transitions.record(&second, &before).await.expect("second");
    {
        let memory = transitions.memory.lock().expect("memory");
        assert!(
            !memory.last.contains_key(&7),
            "an answer that left an address undecided is not remembered"
        );
    }
    // The domain really was removed: the next check, which read the list
    // after that, says so.
    transitions.record(&scope(), &before).await.expect("next");

    let log = log_of_after(transitions, db);
    assert_eq!(reads(&log), 3, "{log}");
    assert_eq!(inserts(&log), 2, "{log}");
    assert_eq!(forgotten(&log), 1, "only the later reading removes: {log}");
}

/// The order of judgments is remembered for a bounded number of
/// environments. When it is dropped for being full, a judgment still under
/// way is not let through as if nothing newer had been recorded: it is
/// dropped, and the next one counts.
#[tokio::test]
async fn a_judgment_under_way_when_the_order_is_dropped_is_not_taken() {
    let db = database(vec![
        nothing_recorded(),
        nothing_recorded(),
        rows(&["a.example.com", "b.example.com"]),
    ]);
    let transitions = ReachabilityTransitions::new(db.clone(), Arc::new(StoredAlarms::default()));
    // Read before a domain was added, and still being checked.
    let under_way = scope();
    let before = [reachable("a.example.com")];
    let after = [reachable("a.example.com"), reachable("b.example.com")];
    let newer = TransitionScope {
        gathered_at: under_way.gathered_at + Duration::from_nanos(1),
        ..scope()
    };
    transitions.record(&newer, &after).await.expect("newer");
    // Judgments of other environments fill the memory of the order.
    {
        let mut memory = transitions.memory.lock().expect("memory");
        for environment_id in 100..100 + MAX_REMEMBERED as i32 {
            memory.newest.insert(environment_id, Instant::now());
        }
    }
    let other = TransitionScope {
        environment_id: 8,
        ..scope()
    };
    transitions.record(&other, &before).await.expect("other");
    {
        let memory = transitions.memory.lock().expect("memory");
        assert_eq!(memory.newest.len(), 1, "the order was dropped");
    }

    let taken = transitions.record(&under_way, &before).await.expect("old");
    assert!(!taken, "a judgment that is dropped says so to its caller");
    {
        let memory = transitions.memory.lock().expect("memory");
        let (_, last) = memory.last.get(&7).expect("remembered");
        assert!(last.contains_key("b.example.com"), "{last:?}");
    }
    // A check that began afterwards is taken, and removes what is gone.
    let taken = transitions.record(&scope(), &before).await.expect("next");
    assert!(taken, "a judgment that is taken says so to its caller");

    let log = log_of_after(transitions, db);
    assert_eq!(reads(&log), 3, "the one under way read nothing: {log}");
    assert_eq!(forgotten(&log), 1, "{log}");
}

/// When the order was dropped, nothing says what was written before: a
/// judgment whose addresses were read before that may not forget either.
#[tokio::test]
async fn a_reading_from_before_the_order_was_dropped_forgets_nothing() {
    let transitions =
        ReachabilityTransitions::new(database(Vec::new()), Arc::new(StoredAlarms::default()));
    let before = Instant::now();
    std::thread::sleep(Duration::from_millis(2));
    transitions.memory.lock().expect("memory").order_floor = Some(Instant::now());
    assert!(!transitions.begin_write(7, before));
    assert!(transitions.begin_write(8, Instant::now()));
}

/// A recovery can be committed without its judgment ever hearing so: the
/// connection drops as the write ends, or the caller gives up at that
/// moment. The alarm of the outage is still open, and the next judgment has
/// nothing left to change. It closes the alarm all the same.
#[tokio::test]
async fn a_recovery_written_without_an_answer_still_closes_the_alarm() {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([
                nothing_recorded(),
                latest_row(None, REACHABLE),
                latest_row(None, REACHABLE),
                latest_row(Some(REACHABLE), NOT_REACHABLE),
                // The recovery is there after all.
                latest_row(Some(NOT_REACHABLE), REACHABLE),
            ])
            .append_exec_results((0..EXECS_BEFORE_THE_RECOVERY).map(|_| done()))
            .append_exec_errors([DbErr::Custom("connection reset".to_string())])
            .append_exec_results((0..8).map(|_| done()))
            .into_connection(),
    );
    let alarms = Arc::new(StoredAlarms::default());
    let transitions =
        ReachabilityTransitions::new(db.clone(), alarms.clone()).with_confirm_after(Duration::ZERO);
    let up = [reachable("a.example.com")];
    let down = [broken("a.example.com")];

    transitions.record(&scope(), &up).await.expect("up");
    transitions
        .record(&scope(), &down)
        .await
        .expect("suspected");
    transitions.record(&scope(), &down).await.expect("down");
    assert_eq!(alarms.raised(), 1);
    transitions
        .record(&scope(), &up)
        .await
        .expect_err("the write did not answer");
    assert_eq!(alarms.resolved(), 0);

    transitions.record(&scope(), &up).await.expect("up, again");
    assert_eq!(alarms.resolved(), 1, "the alarm of an outage that ended");
    assert_eq!(
        inserts(&log_of_after(transitions, db)),
        3,
        "up, down and the recovery that did not answer; nothing after it"
    );
}

/// While a judgment that found the address reachable again is being
/// written, one that finds it broken is not compared with the answer about
/// to be replaced: it waits, and is then taken as the first sight of a
/// break.
#[tokio::test]
async fn a_judgment_is_compared_with_what_is_remembered_only_in_its_turn() {
    let db = database(vec![
        latest_row(Some(REACHABLE), NOT_REACHABLE),
        latest_row(Some(NOT_REACHABLE), REACHABLE),
    ]);
    let alarms = Arc::new(StoredAlarms::already_open());
    let transitions = Arc::new(ReachabilityTransitions::new(db.clone(), alarms.clone()));
    let down = [broken("a.example.com")];
    transitions.record(&scope(), &down).await.expect("broken");

    // The recovery holds the turn; the broken judgment arrives meanwhile.
    let turn = transitions.turn(7);
    let held = turn.lock().await;
    let waiting = tokio::spawn({
        let transitions = transitions.clone();
        async move {
            transitions
                .record(&scope(), &[broken("a.example.com")])
                .await
        }
    });
    // It holds the turn's lock too once it waits for it.
    tokio::time::timeout(Duration::from_secs(5), async {
        while Arc::strong_count(&turn) < 3 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the judgment reached the turn");
    assert!(!waiting.is_finished(), "it waits for its turn");
    // What the recovery leaves behind.
    {
        let mut memory = transitions.memory.lock().expect("memory");
        memory
            .last
            .insert(7, (Instant::now(), judged(&[reachable("a.example.com")])));
    }
    drop(held);
    waiting.await.expect("joined").expect("recorded");

    let suspects = transitions
        .memory
        .lock()
        .expect("memory")
        .suspects
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(suspects, vec![(7, "a.example.com".to_string())]);
}

/// A break is confirmed by being seen twice with nothing else in between.
/// A judgment that saw the address reachable ends the suspicion even when
/// the database fails under it.
#[tokio::test]
async fn an_address_seen_reachable_in_between_is_not_a_confirmed_break() {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([latest_row(None, REACHABLE)])
            .append_exec_results([done(), done()])
            // The judgment that sees it reachable again cannot read.
            .append_exec_errors([DbErr::Custom("connection reset".to_string())])
            .append_query_results([latest_row(None, REACHABLE)])
            .append_exec_results((0..8).map(|_| done()))
            .into_connection(),
    );
    let alarms = Arc::new(StoredAlarms::default());
    let transitions = ReachabilityTransitions::new(db.clone(), alarms.clone())
        .with_confirm_after(Duration::from_millis(20));
    let down = [broken("a.example.com")];

    transitions
        .record(&scope(), &down)
        .await
        .expect("suspected");
    transitions
        .record(&scope(), &[reachable("a.example.com")])
        .await
        .expect_err("the database failed");
    tokio::time::sleep(Duration::from_millis(40)).await;
    transitions
        .record(&scope(), &down)
        .await
        .expect("suspected again");

    assert_eq!(
        alarms.raised(),
        0,
        "seen broken once since it was reachable"
    );
    assert_eq!(inserts(&log_of_after(transitions, db)), 0);
}

/// Judgments of several environments finish at the same moment. One of
/// them removes old history; the others leave it to that one.
#[tokio::test]
async fn history_is_removed_by_one_judgment_at_a_time() {
    let db = database(vec![nothing_recorded(), nothing_recorded()]);
    let transitions = ReachabilityTransitions::new(db.clone(), Arc::new(StoredAlarms::default()));
    let other = TransitionScope {
        environment_id: 8,
        ..scope()
    };

    let running = transitions.pruning.lock().await;
    transitions
        .record(&scope(), &[reachable("a.example.com")])
        .await
        .expect("while a removal runs");
    drop(running);
    transitions
        .record(&other, &[reachable("b.example.com")])
        .await
        .expect("after it");

    let log = log_of_after(transitions, db);
    assert_eq!(inserts(&log), 2, "{log}");
    assert_eq!(prunes(&log), 1, "{log}");
}

/// The longest hostname there can be still gets its alarm: the title is
/// cut to what the alarm store takes, and the message and metadata keep
/// the whole address.
#[test]
fn the_alarm_title_of_a_very_long_address_fits_the_alarm_store() {
    let short = alarm_request(&scope(), "shop.example.com", "No DNS record.", false);
    assert_eq!(short.title, "shop.example.com is not reachable");

    let label = "a".repeat(63);
    let long = format!("{label}.{label}.{label}.{}.example.com", "b".repeat(49));
    assert_eq!(long.len(), 253);
    let request = alarm_request(&scope(), &long, "No DNS record.", false);
    assert_eq!(request.title.chars().count(), 255);
    assert!(
        request.title.ends_with("… is not reachable"),
        "{}",
        request.title
    );
    assert!(request.message.contains(&long));
    assert_eq!(
        request
            .metadata
            .as_ref()
            .and_then(|m| m["address"].as_str()),
        Some(long.as_str())
    );
}

/// A break counts once it has been seen twice, `confirm_after` apart,
/// measured between the two judgments: the time the second one spends
/// waiting for its turn is not time the address was seen broken.
#[tokio::test]
async fn waiting_for_its_turn_does_not_confirm_a_break() {
    let db = database(vec![
        latest_row(None, REACHABLE),
        latest_row(None, REACHABLE),
    ]);
    let alarms = Arc::new(StoredAlarms::default());
    let transitions = Arc::new(
        ReachabilityTransitions::new(db.clone(), alarms.clone())
            .with_confirm_after(Duration::from_millis(250)),
    );
    transitions
        .record(&scope(), &[broken("a.example.com")])
        .await
        .expect("suspected");

    let turn = transitions.turn(scope().environment_id);
    let held = turn.lock().await;
    let waiting = tokio::spawn({
        let transitions = transitions.clone();
        async move {
            transitions
                .record(&scope(), &[broken("a.example.com")])
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    drop(held);
    waiting.await.expect("joined").expect("recorded");

    assert_eq!(alarms.raised(), 0, "seen twice, moments apart");
    drop(turn);
    let transitions =
        Arc::try_unwrap(transitions).unwrap_or_else(|_| panic!("the recorder has one owner"));
    assert_eq!(inserts(&log_of_after(transitions, db)), 0);
}

/// An environment whose addresses never change is still read once a day,
/// which is when history beyond the retention is removed.
#[tokio::test]
async fn a_remembered_answer_is_checked_against_the_database_again_after_a_day() {
    let recorded = || latest_row(None, REACHABLE);
    let up = [reachable("a.example.com")];

    let db = database(vec![recorded(), recorded()]);
    let remembered = ReachabilityTransitions::new(db.clone(), Arc::new(StoredAlarms::default()));
    remembered.record(&scope(), &up).await.expect("read");
    remembered.record(&scope(), &up).await.expect("memory");
    assert_eq!(reads(&log_of_after(remembered, db)), 1);

    let db = database(vec![recorded(), recorded()]);
    let stale = ReachabilityTransitions::new(db.clone(), Arc::new(StoredAlarms::default()))
        .with_revisit_after(Duration::ZERO);
    stale.record(&scope(), &up).await.expect("read");
    stale.record(&scope(), &up).await.expect("read again");
    let log = log_of_after(stale, db);
    assert_eq!(reads(&log), 2, "{log}");
    assert_eq!(inserts(&log), 0, "{log}");
    assert_eq!(prunes(&log), 1, "still once a day: {log}");
}

/// A suspected break of an environment that is never judged again (it
/// was deleted, its monitor turned off) does not stay in memory.
#[tokio::test]
async fn a_suspected_break_of_an_environment_never_judged_again_is_dropped() {
    let db = database(vec![latest_row(None, REACHABLE), nothing_recorded()]);
    let transitions = ReachabilityTransitions::new(db.clone(), Arc::new(StoredAlarms::default()))
        .with_suspect_kept(Duration::ZERO);
    let suspects = |transitions: &ReachabilityTransitions| {
        transitions
            .memory
            .lock()
            .expect("memory")
            .suspects
            .keys()
            .cloned()
            .collect::<Vec<_>>()
    };

    transitions
        .record(&scope(), &[broken("a.example.com")])
        .await
        .expect("suspected");
    assert_eq!(
        suspects(&transitions),
        vec![(7, "a.example.com".to_string())]
    );

    // Another environment is judged; environment 7 never is again.
    let other = TransitionScope {
        environment_id: 8,
        ..scope()
    };
    transitions
        .record(&other, &[reachable("b.example.com")])
        .await
        .expect("another environment");
    assert!(suspects(&transitions).is_empty());
}

#[tokio::test]
async fn the_memory_of_suspected_breaks_is_capped() {
    let db = database(vec![nothing_recorded()]);
    let transitions = ReachabilityTransitions::new(db.clone(), Arc::new(StoredAlarms::default()));
    {
        let mut memory = transitions.memory.lock().expect("memory");
        let now = Instant::now();
        for environment_id in 0..MAX_REMEMBERED as i32 {
            memory
                .suspects
                .insert((1000 + environment_id, "a.example.com".to_string()), now);
        }
    }
    transitions
        .record(&scope(), &[reachable("a.example.com")])
        .await
        .expect("recorded");
    assert!(transitions
        .memory
        .lock()
        .expect("memory")
        .suspects
        .is_empty());
}

#[tokio::test]
async fn a_database_failure_names_the_environment_and_is_tried_again() {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_exec_errors([DbErr::Custom("connection reset".to_string())])
            // The next judgment starts over.
            .append_query_results([nothing_recorded()])
            .append_exec_results((0..8).map(|_| done()))
            .into_connection(),
    );
    let transitions = ReachabilityTransitions::new(db.clone(), Arc::new(StoredAlarms::default()));
    let up = [reachable("a.example.com")];

    let error = transitions
        .record(&scope(), &up)
        .await
        .expect_err("the database failed");
    assert!(matches!(
        error,
        TransitionError::Database {
            environment_id: 7,
            ..
        }
    ));
    assert!(error.to_string().contains("environment 7"), "{error}");
    // `observe` swallows it, and nothing was remembered, so the next
    // judgment writes the row.
    transitions.observe(&scope(), &up).await;

    assert_eq!(inserts(&log_of_after(transitions, db)), 1);
}

/// A custom domain served by this machine whose certificate is valid, and
/// then expires. DNS still points here all along. The address turns not
/// reachable once (after it is seen twice) and one alarm is raised; the
/// same judgment afterwards writes and raises nothing more.
#[tokio::test]
async fn a_certificate_that_expires_breaks_the_address_once_and_raises_one_alarm() {
    use crate::reachability::certificate_check::{
        judge_all, served_by_temps, Install, StoredCertificate,
    };
    use crate::reachability::compute::Resolution;

    let install = Install {
        external_tls: false,
        on_demand: None,
        generated: crate::reachability::certificate_check::GeneratedHosts::Https,
        generated_links_https: true,
    };
    let now = chrono::Utc::now();
    let served = |expires: chrono::DateTime<chrono::Utc>| {
        let mut verdict = reachable("a.example.com");
        verdict.way_in = Some("direct:control-plane".to_string());
        let judged = vec![(
            verdict,
            Resolution::Ips(vec!["203.0.113.7".parse().expect("an address")]),
        )];
        assert!(served_by_temps(&judged));
        let stored = vec![(
            "a.example.com".to_string(),
            StoredCertificate {
                status: "active".to_string(),
                served: true,
                expires: Some(expires),
                updated_at: now - chrono::Duration::days(60),
                failure: None,
                lists_base_name: false,
            },
        )];
        judge_all(
            judged,
            &install,
            &[],
            &stored,
            &std::collections::HashMap::new(),
            now,
        )
    };
    let valid = served(now + chrono::Duration::days(30));
    let expired = served(now - chrono::Duration::hours(1));
    assert_eq!(valid[0].state, ReachState::Reachable);
    assert_eq!(expired[0].state, ReachState::NotReachable);
    assert!(expired[0]
        .reason
        .starts_with("The certificate for a.example.com expired on "));

    let db = database(vec![
        nothing_recorded(),
        latest_row(None, REACHABLE),
        latest_row(None, REACHABLE),
    ]);
    let alarms = Arc::new(StoredAlarms::default());
    let transitions =
        ReachabilityTransitions::new(db.clone(), alarms.clone()).with_confirm_after(Duration::ZERO);

    transitions.record(&scope(), &valid).await.expect("valid");
    transitions.record(&scope(), &expired).await.expect("seen");
    assert_eq!(alarms.raised(), 0, "a break is confirmed by a second look");
    transitions.record(&scope(), &expired).await.expect("again");
    assert_eq!(alarms.raised(), 1);
    transitions.record(&scope(), &expired).await.expect("still");
    transitions.record(&scope(), &expired).await.expect("still");
    assert_eq!(alarms.raised(), 1, "one alarm for the outage");

    let log = log_of_after(transitions, db);
    assert_eq!(inserts(&log), 2, "reachable, then not reachable: {log}");
}

/// A real database with every migration applied. `None`, to skip, only
/// when there is no container runtime to start one; a migration or a
/// schema that fails is a failure of the test.
async fn real_database() -> Option<temps_test_utils::TestDatabase> {
    match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(test_db) => Some(test_db),
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("no container runtime; skipping: {error}");
            None
        }
        Err(error) => panic!("could not prepare the test database: {error}"),
    }
}

/// A project and an environment in a real database, and the scope a
/// judgment of that environment carries.
async fn stored_scope(db: &Arc<DatabaseConnection>) -> TransitionScope {
    use sea_orm::{ActiveModelTrait, Set};
    use temps_entities::projects;

    let now = chrono::Utc::now();
    let project = projects::ActiveModel {
        name: Set("Shop".into()),
        repo_name: Set("shop".into()),
        repo_owner: Set("owner".into()),
        slug: Set("shop".into()),
        preset: Set(temps_entities::preset::Preset::NextJs),
        directory: Set("/".into()),
        main_branch: Set("main".into()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("project");
    let environment_id = stored_environment(db, project.id, "production").await;
    TransitionScope {
        project_id: project.id,
        project_slug: "shop".into(),
        environment_id,
        environment_name: "production".into(),
        deployment_id: None,
        deployed: true,
        gathered_at: Instant::now(),
    }
}

/// One more environment of a project, in a real database.
async fn stored_environment(db: &Arc<DatabaseConnection>, project_id: i32, name: &str) -> i32 {
    use sea_orm::{ActiveModelTrait, Set};
    use temps_entities::environments;

    let now = chrono::Utc::now();
    environments::ActiveModel {
        project_id: Set(project_id),
        name: Set(name.into()),
        slug: Set(name.into()),
        subdomain: Set(format!("shop-{name}")),
        host: Set(String::new()),
        upstreams: Set(Default::default()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("environment")
    .id
}

/// History beyond the retention goes, for every environment at once; the
/// newest row of an address stays however old it is, because it is the
/// address's current state.
#[tokio::test]
async fn history_beyond_the_retention_is_removed_and_the_current_state_kept() {
    let Some(test_db) = real_database().await else {
        return;
    };
    let db = test_db.connection_arc();
    let scope = stored_scope(&db).await;
    let stored =
        |address: &'static str, from: Option<&'static str>, state: &'static str, days_ago: i32| {
            let db = db.clone();
            async move {
                db.execute(Statement::from_sql_and_values(
                    DatabaseBackend::Postgres,
                    "INSERT INTO reachability_transitions \
                 (environment_id, address, way_in, from_state, state, reason, at) \
                 VALUES ($1, $2, 'dns', $3, $4, 'recorded earlier', \
                         now() - make_interval(days => $5))",
                    [
                        scope.environment_id.into(),
                        address.into(),
                        from.map(str::to_string).into(),
                        state.into(),
                        days_ago.into(),
                    ],
                ))
                .await
                .expect("a stored transition");
            }
        };
    let beyond = TRANSITION_RETENTION_DAYS as i32 + 30;
    // Two rows beyond the retention: only the older one goes.
    stored("old.example.com", None, REACHABLE, beyond + 60).await;
    stored("old.example.com", Some(REACHABLE), NOT_REACHABLE, beyond).await;
    // One row, beyond the retention: it is the current state.
    stored("lone.example.com", None, REACHABLE, beyond).await;
    // Inside the retention: untouched.
    stored("new.example.com", None, NOT_REACHABLE, 10).await;
    stored("new.example.com", Some(NOT_REACHABLE), REACHABLE, 1).await;

    // A judgment that agrees with what is stored writes nothing, and is
    // when the daily removal runs.
    let transitions =
        ReachabilityTransitions::new(db.clone(), Arc::new(StoredAlarms::already_open()));
    transitions
        .record(
            &scope,
            &[
                broken("old.example.com"),
                reachable("lone.example.com"),
                reachable("new.example.com"),
            ],
        )
        .await
        .expect("recorded");

    let kept = db
        .query_all(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT address, state FROM reachability_transitions \
             WHERE environment_id = $1 ORDER BY address, at, id",
            [scope.environment_id.into()],
        ))
        .await
        .expect("read transitions")
        .into_iter()
        .map(|row| {
            (
                row.try_get::<String>("", "address").expect("address"),
                row.try_get::<String>("", "state").expect("state"),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        kept,
        vec![
            ("lone.example.com".to_string(), REACHABLE.to_string()),
            ("new.example.com".to_string(), NOT_REACHABLE.to_string()),
            ("new.example.com".to_string(), REACHABLE.to_string()),
            ("old.example.com".to_string(), NOT_REACHABLE.to_string()),
        ]
    );
}

struct QuietNotifications;

#[async_trait]
impl temps_core::notifications::NotificationService for QuietNotifications {
    async fn send_email(
        &self,
        _message: temps_core::notifications::EmailMessage,
    ) -> Result<(), temps_core::notifications::NotificationError> {
        Ok(())
    }
    async fn send_notification(
        &self,
        _notification: temps_core::notifications::NotificationData,
    ) -> Result<(), temps_core::notifications::NotificationError> {
        Ok(())
    }
    async fn is_configured(&self) -> Result<bool, temps_core::notifications::NotificationError> {
        Ok(true)
    }
}

struct QuietQueue;

#[async_trait]
impl temps_core::JobQueue for QuietQueue {
    async fn send(&self, _job: temps_core::Job) -> Result<(), temps_core::QueueError> {
        Ok(())
    }
    fn subscribe(&self) -> Box<dyn temps_core::JobReceiver> {
        struct Never;
        #[async_trait]
        impl temps_core::JobReceiver for Never {
            async fn recv(&mut self) -> Result<temps_core::Job, temps_core::QueueError> {
                std::future::pending().await
            }
        }
        Box::new(Never)
    }
}

/// The alarm service itself, against a real database: an outage that
/// already has an open alarm is not raised twice, a second outage inside
/// the alarm cooldown is reported as held back instead of as raised, and
/// it is raised once the cooldown has passed.
#[tokio::test]
async fn the_alarm_service_raises_an_outage_once_and_says_when_it_holds_one_back() {
    let Some(test_db) = real_database().await else {
        return;
    };
    let db = test_db.connection_arc();
    let scope = stored_scope(&db).await;
    let service = |cooldown: Option<chrono::Duration>| {
        let service = AlarmService::new(
            db.clone(),
            Arc::new(QuietNotifications),
            Arc::new(QuietQueue),
        );
        AlarmServiceRouteAlarms::new(Arc::new(match cooldown {
            Some(cooldown) => service.with_cooldown(cooldown),
            None => service,
        }))
    };
    let alarms = service(None);
    let stored = || {
        let db = db.clone();
        async move {
            db.query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT status FROM alarms \
                 WHERE environment_id = $1 AND alarm_type = 'address_unreachable' \
                 ORDER BY id",
                [scope.environment_id.into()],
            ))
            .await
            .expect("read alarms")
            .into_iter()
            .map(|row| row.try_get::<String>("", "status").expect("status"))
            .collect::<Vec<_>>()
        }
    };
    let reason = "No DNS record for shop.example.com exists.";

    assert!(alarms
        .open(&scope, "shop.example.com", reason, false)
        .await
        .expect("raised"));
    assert_eq!(stored().await, ["firing"]);

    // The same outage again (a restart, a retry): one alarm stands.
    assert!(alarms
        .open(&scope, "shop.example.com", reason, false)
        .await
        .expect("already open"));
    assert_eq!(stored().await, ["firing"]);

    alarms
        .close(scope.project_id, scope.environment_id)
        .await
        .expect("closed");
    assert_eq!(stored().await, ["resolved"]);

    // A second outage minutes later is inside the cooldown: no alarm, and
    // the caller is told so instead of believing one was raised.
    assert!(!alarms
        .open(&scope, "shop.example.com", reason, false)
        .await
        .expect("held back"));
    assert_eq!(stored().await, ["resolved"]);

    // Another environment of the same project, with no deployment recorded
    // either, is not inside this one's cooldown: its outage is raised.
    let staging = TransitionScope {
        environment_id: stored_environment(&db, scope.project_id, "staging").await,
        environment_name: "staging".into(),
        ..scope.clone()
    };
    assert!(alarms
        .open(&staging, "staging.example.com", reason, false)
        .await
        .expect("another environment"));
    assert_eq!(stored().await, ["resolved"], "production's alarms");

    // Asked again once the cooldown has passed, it is raised.
    assert!(service(Some(chrono::Duration::zero()))
        .open(&scope, "shop.example.com", reason, false)
        .await
        .expect("raised after the cooldown"));
    assert_eq!(stored().await, ["resolved", "firing"]);
}

/// The SQL against a real database: rows, the newest-row rule and what a
/// public status page reads from them.
#[tokio::test]
async fn transitions_are_stored_and_the_newest_row_is_the_current_state() {
    let Some(test_db) = real_database().await else {
        return;
    };
    let db = test_db.connection_arc();
    let scope = stored_scope(&db).await;
    let environment_id = scope.environment_id;
    let alarms = Arc::new(StoredAlarms::default());
    let transitions =
        ReachabilityTransitions::new(db.clone(), alarms.clone()).with_confirm_after(Duration::ZERO);

    let rows = |db: Arc<DatabaseConnection>, environment_id: i32| async move {
        db.query_all(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT address, from_state, state FROM reachability_transitions \
             WHERE environment_id = $1 ORDER BY at, id",
            [environment_id.into()],
        ))
        .await
        .expect("read transitions")
        .into_iter()
        .map(|row| {
            (
                row.try_get::<String>("", "address").expect("address"),
                row.try_get::<Option<String>>("", "from_state")
                    .expect("from_state"),
                row.try_get::<String>("", "state").expect("state"),
            )
        })
        .collect::<Vec<_>>()
    };

    let up = [
        reachable("shop.example.com"),
        never_set_up("shop-production.localho.st"),
    ];
    let down = [
        broken("shop.example.com"),
        never_set_up("shop-production.localho.st"),
    ];
    transitions.record(&scope, &up).await.expect("up");
    transitions.record(&scope, &up).await.expect("up again");
    transitions.record(&scope, &down).await.expect("down, once");
    assert_eq!(
        rows(db.clone(), environment_id).await,
        vec![("shop.example.com".into(), None, REACHABLE.to_string())],
        "a local address is never recorded, and a break waits to be confirmed"
    );
    transitions
        .record(&scope, &down)
        .await
        .expect("down, twice");
    transitions
        .record(&scope, &down)
        .await
        .expect("down, still");
    assert_eq!(
        rows(db.clone(), environment_id).await,
        vec![
            ("shop.example.com".into(), None, REACHABLE.to_string()),
            (
                "shop.example.com".into(),
                Some(REACHABLE.to_string()),
                NOT_REACHABLE.to_string()
            ),
        ]
    );
    assert_eq!(alarms.raised(), 1);

    // A second recorder (a restart, or another process) agrees with what
    // is stored and adds nothing.
    let restarted = ReachabilityTransitions::new(db.clone(), alarms.clone());
    restarted.record(&scope, &down).await.expect("restart");
    assert_eq!(rows(db.clone(), environment_id).await.len(), 2);
    assert_eq!(alarms.raised(), 1);
    assert_eq!(alarms.resolved(), 0, "the outage is still open");

    // The domain is removed from the environment: its rows go, and the
    // episode closes.
    let later = TransitionScope {
        gathered_at: Instant::now(),
        ..scope.clone()
    };
    restarted
        .record(&later, &[never_set_up("shop-production.localho.st")])
        .await
        .expect("forgotten");
    assert!(rows(db.clone(), environment_id).await.is_empty());
    assert_eq!(alarms.resolved(), 1);
}

/// An upgrade against a real database: the rows an earlier version wrote
/// raise nothing by themselves, and what is public from then on is known.
#[tokio::test]
async fn an_upgrade_raises_no_alarm_for_addresses_that_moved_inside_before_it() {
    let Some(test_db) = real_database().await else {
        return;
    };
    let db = test_db.connection_arc();
    let scope = stored_scope(&db).await;
    let environment_id = scope.environment_id;
    // As the earlier version left them: one was public once, one was only
    // ever private and recorded as not reachable for it.
    db.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "INSERT INTO reachability_transitions (environment_id, address, state, reason) \
         VALUES ($1, 'moved.example.com', 'reachable', 'Answered.'), \
                ($1, 'inside.example.com', 'not_reachable', 'A private address.')",
        [environment_id.into()],
    ))
    .await
    .expect("rows of an earlier version");
    let rows = |filter: &'static str| {
        let db = db.clone();
        async move {
            db.query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                format!(
                    "SELECT COUNT(*) AS n FROM reachability_transitions \
                     WHERE environment_id = $1 AND {filter}"
                ),
                [environment_id.into()],
            ))
            .await
            .expect("count")
            .expect("one row")
            .try_get::<i64>("", "n")
            .expect("n")
        }
    };
    let alarms = Arc::new(StoredAlarms::default());
    let start = || {
        ReachabilityTransitions::new(db.clone(), alarms.clone()).with_confirm_after(Duration::ZERO)
    };
    let now = || TransitionScope {
        gathered_at: Instant::now(),
        ..scope.clone()
    };
    let inside_both = [
        inside("moved.example.com", true),
        inside("inside.example.com", true),
    ];

    let upgraded = start();
    for _ in 0..3 {
        upgraded.record(&now(), &inside_both).await.expect("inside");
    }
    assert_eq!(alarms.raised(), 0, "the upgrade alone raises nothing");
    assert_eq!(rows("address = 'moved.example.com'").await, 1);
    assert_eq!(
        rows("address = 'inside.example.com'").await,
        0,
        "an address that opens inside is no longer an outage"
    );

    // Public again under this version: known from now on, across a restart.
    let public = [
        reachable("moved.example.com"),
        inside("inside.example.com", true),
    ];
    upgraded.record(&now(), &public).await.expect("public");
    assert_eq!(rows("extent = 'internet'").await, 1);
    let restarted = start();
    for _ in 0..3 {
        restarted
            .record(&now(), &inside_both)
            .await
            .expect("moved inside");
    }
    assert_eq!(alarms.raised(), 1);
    assert_eq!(rows("state = 'not_reachable'").await, 1);

    // What the console reads says so on the address that broke, and not on
    // the one that was only ever inside.
    // Pointed at the server's own loopback, it has no private network, and
    // its check failing or not running leaves it nobody who can open it.
    let mut on_loopback = broken("moved.example.com");
    for state in [InternalState::NotReachable, InternalState::NotChecked] {
        on_loopback.internal = Some(InternalReach {
            state,
            extent: Some(ReachExtent::ThisComputer),
            url: None,
            reason: String::new(),
            action: None,
        });
        let mut judged = [on_loopback.clone()];
        mark_lost_internet(&db, environment_id, &mut judged).await;
        assert!(judged[0].lost_internet_at.is_some(), "{state:?}");
    }

    let mut judged = inside_both.clone();
    mark_lost_internet(&db, environment_id, &mut judged).await;
    assert!(judged[0].lost_internet_at.is_some());
    assert_eq!(judged[1].lost_internet_at, None);
    let summary = summarize(&judged).expect("summary");
    assert!(summary.lost_internet);
    assert_eq!(summary.extent, Some(ReachExtent::Network));

    restarted.record(&now(), &public).await.expect("recovered");
    assert_eq!(alarms.resolved(), 1);
    let mut judged = public.clone();
    mark_lost_internet(&db, environment_id, &mut judged).await;
    assert!(judged.iter().all(|a| a.lost_internet_at.is_none()));
}

/// An address that broke while it was private was never open from the
/// internet, and is not said to have lost it once it is made public.
#[tokio::test]
async fn an_address_open_on_a_network_only_never_lost_the_internet() {
    let Some(test_db) = real_database().await else {
        return;
    };
    let db = test_db.connection_arc();
    let scope = stored_scope(&db).await;
    let alarms = Arc::new(StoredAlarms::default());
    let recorder =
        ReachabilityTransitions::new(db.clone(), alarms.clone()).with_confirm_after(Duration::ZERO);
    let judge = |addresses: Vec<AddressReachability>| {
        let scope = TransitionScope {
            gathered_at: Instant::now(),
            ..scope.clone()
        };
        let recorder = &recorder;
        async move { recorder.record(&scope, &addresses).await.expect("judged") }
    };
    let mut private = reachable("tools.example.com");
    private.audience = Audience::Private;
    let mut down = broken("tools.example.com");
    down.audience = Audience::Private;
    judge(vec![private]).await;
    judge(vec![down.clone()]).await;
    judge(vec![down]).await;
    assert_eq!(alarms.raised(), 1);

    let mut public = [inside("tools.example.com", false)];
    mark_lost_internet(&db, scope.environment_id, &mut public).await;
    assert_eq!(public[0].lost_internet_at, None);
}
