// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! "Can visitors get to it?" as a status of its own.
//!
//! The uptime monitor of an environment asks this server's own proxy whether
//! the app answers, so a broken route (DNS, a tunnel, a certificate) no
//! longer shows as the app being down. It is said here instead, as
//! reachability (ADR 064) judges the route, the certificate of an address
//! this machine serves over HTTPS included
//! ([`super::certificate_check`]).
//!
//! - [`summarize`] turns the addresses of an environment into the one line
//!   lists show beside Up and Down.
//! - [`ReachabilityTransitions`] writes a row each time an address changes
//!   between reachable and not reachable, and raises one alarm per
//!   environment when an address that was reachable stops being so. The
//!   alarm closes when every such address is reachable again.
//!
//! Only addresses a way in was set up for are recorded: an address that only
//! opens on this computer, or that nothing was ever set up for, is not an
//! outage (ADR 068 D4). An address that was recorded as reachable had a way
//! in, whatever it looks like afterwards: a generated host whose DNS record
//! goes away is a break, not an address to forget. While Temps is still
//! checking or cannot tell, the recorded state stays as it is, so a lookup
//! that fails once changes nothing. A break is recorded once it has been
//! seen twice, at least [`CONFIRM_AFTER`] apart.
//!
//! An address that DNS points inside a network is another matter: whether it
//! opens there ([`super::internal_check`]) says nothing about the internet.
//! One that was only ever internal is not recorded, so it raises no alarm
//! and is no outage on a status page. One that was open from the internet
//! (`extent` on its row says so) and that DNS now moves inside is a break
//! for its visitors, even while it opens on the network. A row from before
//! `extent` was recorded says neither, and changes nothing until its address
//! is judged open from the internet again.
//!
//! The alarm follows what is recorded, not the moment it changed: when
//! opening or closing it fails, is held back by the alarm cooldown, or the
//! server stops between the two, the next judgment sets it right. A caller
//! that gives up on a judgment (the deployment path has a timeout) does not
//! stop an alarm that is being opened or closed: that runs to its end.
//!
//! Judgments of one environment are taken one at a time, and one made from
//! an older reading of the environment's addresses than the last one taken
//! is dropped: it would forget an address added since. For the same reason
//! a recorded address is forgotten only by a judgment whose addresses were
//! read after the last one was written; any other leaves it to the next.
//!
//! Cost: one comparison in memory per judgment. The database is read once per
//! environment after a start and once a day ([`REVISIT_AFTER`]), and written
//! only when a state changes, so the table grows with changes, not with
//! checks. History beyond [`TRANSITION_RETENTION_DAYS`] is removed once a
//! day for every environment. The one exception to the retention: an address
//! that leaves its environment (a domain is removed) takes its rows with it
//! at once, because the newest row of an address is read as a current state
//! and a removed address has none. The memory is bounded by
//! [`MAX_REMEMBERED`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, Statement, TransactionTrait,
};
use temps_alarms::{AlarmError, AlarmService, AlarmSeverity, AlarmType, FireAlarmRequest};
use temps_core::environment_address::{ReachExtent, ReachSummary, ReachSummaryState};
use temps_core::retry::RetryConfig;
use temps_entities::reachability_transitions::{NOT_REACHABLE, REACHABLE};
use thiserror::Error;
use tracing::{debug, error, info, warn};

use super::compute::is_local_only;
use super::model::{AddressReachability, ReachState};

/// How long a transition is kept. The newest row of an address is kept
/// whatever its age: it is the address's current state.
pub const TRANSITION_RETENTION_DAYS: i64 = 90;

/// How long an address has to stay not reachable before the break is
/// recorded. Addresses are judged about once a minute, so a break is seen
/// twice before anyone is told.
pub const CONFIRM_AFTER: Duration = Duration::from_secs(30);

/// Most environments, and most suspected breaks, kept in memory; beyond it
/// that memory is dropped: the states are read again from the database and
/// a suspected break is confirmed from the start.
const MAX_REMEMBERED: usize = 4096;

/// How long an environment's remembered answer stands before the database is
/// asked again. It is what lets old history be removed for an environment
/// whose addresses never change.
pub const REVISIT_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

/// How often history beyond the retention is removed, for every environment.
const PRUNE_EVERY: Duration = Duration::from_secs(24 * 60 * 60);

/// How long a suspected break is remembered when its environment is not
/// judged again (it was deleted, or its monitor turned off).
const SUSPECT_KEPT: Duration = Duration::from_secs(24 * 60 * 60);

/// Attempts to open or close the alarm: a database blip must not lose it.
const ALARM_ATTEMPTS: u32 = 4;

/// Advisory lock class of one environment's transitions, so two judgments of
/// the same environment cannot both record the same change.
const LOCK_CLASS: i32 = 0x7265_6163;

/// The one line a list shows for an environment: how many of the addresses
/// visitors could use are reachable.
///
/// An address that only opens on this computer is counted only when the
/// environment has no other: with a real address beside it, it is not one
/// visitors are missing. `None` when there is no address to judge.
///
/// `state` is about the people each address is for; what Temps opened from
/// its own server is said beside it, in `extent` and `internal`.
pub fn summarize(addresses: &[AddressReachability]) -> Option<ReachSummary> {
    if addresses.is_empty() {
        return None;
    }
    let extent = addresses.iter().filter_map(|a| a.reach_extent()).max();
    let opens_inside =
        |a: &AddressReachability| a.state != ReachState::Reachable && a.reach_extent().is_some();
    let lost_internet = addresses.iter().any(|a| a.lost_internet_at.is_some());
    let outward: Vec<&AddressReachability> = addresses
        .iter()
        .filter(|a| {
            !is_local_only(&a.address) && a.reach_extent() != Some(ReachExtent::ThisComputer)
        })
        .collect();
    if outward.is_empty() {
        return Some(ReachSummary {
            state: ReachSummaryState::LocalOnly,
            reachable: 0,
            total: addresses.len() as u32,
            reason: addresses.first().map(|a| a.reason.clone()),
            extent,
            internal: addresses.iter().filter(|a| opens_inside(a)).count() as u32,
            lost_internet,
        });
    }
    let total = outward.len() as u32;
    let reachable = outward
        .iter()
        .filter(|a| a.state == ReachState::Reachable)
        .count() as u32;
    let broken = outward.iter().find(|a| a.state == ReachState::NotReachable);
    let undecided = outward
        .iter()
        .find(|a| matches!(a.state, ReachState::Checking | ReachState::Unknown));
    let state = if reachable == total {
        ReachSummaryState::Reachable
    } else if reachable > 0 {
        ReachSummaryState::PartlyReachable
    } else if undecided.is_none() {
        // Every address is settled as broken.
        ReachSummaryState::NotReachable
    } else {
        // "Visitors cannot get in at any address" is not said while Temps
        // is still checking one of them.
        ReachSummaryState::Unknown
    };
    let reason = match state {
        ReachSummaryState::Reachable => None,
        _ => broken.or(undecided).map(|a| a.reason.clone()),
    };
    Some(ReachSummary {
        state,
        reachable,
        total,
        reason,
        extent,
        internal: outward.iter().filter(|a| opens_inside(a)).count() as u32,
        lost_internet,
    })
}

/// Say on each address DNS points inside a network, or at the computer Temps
/// runs on, whether, and when, it
/// stopped being open from the internet ([`AddressReachability::lost_internet_at`]).
/// Most environments have no such address, and are not looked up. A failed
/// read is logged and leaves it unsaid: the alarm does not depend on it.
pub(crate) async fn mark_lost_internet(
    db: &DatabaseConnection,
    environment_id: i32,
    addresses: &mut [AddressReachability],
) {
    let inside = |a: &AddressReachability| {
        !a.audience.is_private()
            && a.state != ReachState::Reachable
            && (a.private_dns.is_some()
                || a.reach_extent().is_some()
                // Loopback, whose check failed or did not run: no private
                // network, and nobody who can open it.
                || a.internal.is_some())
    };
    if !addresses.iter().any(inside) {
        return;
    }
    let lost = match lost_since(db, environment_id).await {
        Ok(lost) => lost,
        Err(error) => {
            warn!(
                environment_id,
                %error,
                "could not read whether the environment's addresses were open from the internet"
            );
            return;
        }
    };
    for address in addresses.iter_mut().filter(|a| inside(a)) {
        address.lost_internet_at = lost.get(&address.address).copied();
    }
}

/// The addresses of an environment recorded as broken for the internet, and
/// since when. A break says who the address was open to; one that was open on
/// a network only lost no internet. A row from before that was recorded is
/// taken for a public address, as nearly every one was.
async fn lost_since(
    db: &DatabaseConnection,
    environment_id: i32,
) -> Result<HashMap<String, temps_core::UtcDateTime>, DbErr> {
    let rows = db
        .query_all(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT address, at FROM ( \
               SELECT DISTINCT ON (address) address, from_state, state, extent, at \
               FROM reachability_transitions \
               WHERE environment_id = $1 \
               ORDER BY address, at DESC, id DESC) newest \
             WHERE state = $2 AND from_state = $3 AND (extent IS NULL OR extent = $4)",
            [
                environment_id.into(),
                NOT_REACHABLE.into(),
                REACHABLE.into(),
                ReachExtent::Internet.as_str().into(),
            ],
        ))
        .await?;
    rows.into_iter()
        .map(|row| Ok((row.try_get("", "address")?, row.try_get("", "at")?)))
        .collect()
}

/// One address as a judgment left it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Seen {
    /// A way in was set up, and it works or it does not.
    Settled {
        reachable: bool,
        way_in: Option<String>,
        reason: String,
        /// Who can open it, while someone can.
        extent: Option<ReachExtent>,
    },
    /// DNS points it inside a network, or at the computer Temps runs on: it
    /// is not for the internet, or no longer. Whether that is a break
    /// depends on what is recorded: it is one for an address that was open
    /// from the internet, and nothing for any other.
    Inside {
        /// Whether Temps opened it there.
        opens: bool,
        reason: String,
    },
    /// Not reachable, in a way that by itself reads as "nothing was ever set
    /// up" (a generated host with no DNS record and no tunnel). Whether it
    /// is a break depends on what is recorded: it is one for an address
    /// that was reachable, and nothing for an address never recorded.
    NothingSetUp { reason: String },
    /// Being set up, or Temps cannot tell: what is recorded stays.
    Undecided,
}

/// What a judgment says about each address of the environment.
///
/// With nothing deployed there is no route to judge: its addresses are left
/// out, which forgets them and closes their alarm. The app being gone is the
/// uptime monitor's to say.
pub(crate) fn seen(addresses: &[AddressReachability], deployed: bool) -> BTreeMap<String, Seen> {
    addresses
        .iter()
        .filter_map(|a| {
            let seen = match a.state {
                ReachState::Reachable => Seen::Settled {
                    reachable: true,
                    way_in: a.way_in.clone(),
                    reason: a.reason.clone(),
                    extent: a.reach_extent(),
                },
                ReachState::NotReachable if a.nothing_set_up && !deployed => return None,
                // `internal` too when that check failed or did not run: a
                // name at loopback has no private network to say it by.
                _ if a.private_dns.is_some()
                    || a.reach_extent().is_some()
                    || a.internal.is_some() =>
                {
                    Seen::Inside {
                        opens: a.reach_extent().is_some(),
                        reason: a.reason.clone(),
                    }
                }
                ReachState::NotReachable if a.nothing_set_up => Seen::NothingSetUp {
                    reason: a.reason.clone(),
                },
                ReachState::NotReachable => Seen::Settled {
                    reachable: false,
                    way_in: a.way_in.clone(),
                    reason: a.reason.clone(),
                    extent: None,
                },
                ReachState::Checking | ReachState::Unknown => Seen::Undecided,
            };
            Some((a.address.clone(), seen))
        })
        .collect()
}

/// The newest recorded transition of an address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Recorded {
    /// The state it left; `None` the first time it was judged.
    pub from: Option<bool>,
    pub reachable: bool,
    /// Who it is open to, or was when it was last judged reachable. `None`
    /// for a row from before this was recorded.
    pub extent: Option<ReachExtent>,
}

impl Recorded {
    /// It was reachable and no longer is: the condition the alarm is about.
    fn broke(self) -> bool {
        self.from == Some(true) && !self.reachable
    }

    /// It broke, and was not known to be open on a network only.
    fn broke_for_the_internet(self) -> bool {
        self.broke()
            && !matches!(
                self.extent,
                Some(ReachExtent::Network | ReachExtent::ThisComputer)
            )
    }
}

/// A row to write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Change {
    pub address: String,
    pub from: Option<bool>,
    pub reachable: bool,
    pub way_in: Option<String>,
    pub reason: String,
    pub extent: Option<ReachExtent>,
}

/// What the alarm of an environment does after a judgment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Episode {
    Unchanged,
    /// An address that was reachable stopped being so, and none was broken
    /// before: tell the operator once.
    Opened {
        address: String,
        reason: String,
        /// Whether any recorded address of the environment is still
        /// reachable.
        another_is_reachable: bool,
    },
    /// Every address that broke is reachable again, or gone.
    Closed,
}

/// What to write for one judgment of an environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Plan {
    pub changes: Vec<Change>,
    /// Recorded addresses the environment no longer has a way in for, and
    /// ones that were never open from anywhere outside and now open inside.
    pub forget: Vec<String>,
    /// Reachable addresses whose row does not say who they are open to, or
    /// says it wrong: the row is marked, no change is recorded.
    pub mark: Vec<(String, ReachExtent)>,
    /// Addresses seen not reachable for the first time: asked again before
    /// anything is recorded.
    pub unconfirmed: Vec<String>,
    /// Recorded addresses this judgment did not see and may not forget
    /// ([`plan_in_order`]): left for the next judgment.
    pub forget_postponed: bool,
    pub episode: Episode,
    /// The recorded state once the plan is written.
    pub after: BTreeMap<String, Recorded>,
}

/// [`plan_in_order`] for the judgment that read the addresses last.
#[cfg(test)]
pub(crate) fn plan(
    recorded: &BTreeMap<String, Recorded>,
    seen: &BTreeMap<String, Seen>,
    confirmed: impl Fn(&str) -> bool,
) -> Plan {
    plan_in_order(recorded, seen, confirmed, true)
}

/// Decide what one judgment changes. `confirmed` says whether a break of the
/// named address has been seen for long enough to record.
///
/// `may_forget` is whether the judgment's list of addresses was read after
/// the last judgment was written: only then does a recorded address missing
/// from it mean the address is gone. Otherwise the address may have been
/// added, and recorded, since the list was read, and its history is left
/// for the next judgment to decide.
pub(crate) fn plan_in_order(
    recorded: &BTreeMap<String, Recorded>,
    seen: &BTreeMap<String, Seen>,
    confirmed: impl Fn(&str) -> bool,
    may_forget: bool,
) -> Plan {
    let mut after = recorded.clone();
    let mut changes = Vec::new();
    let mut unconfirmed = Vec::new();
    let mut mark = Vec::new();
    let mut never_outside = Vec::new();
    for (address, seen) in seen {
        let before = recorded.get(address).copied();
        let (reachable, way_in, reason, extent) = match seen {
            Seen::Settled {
                reachable,
                way_in,
                reason,
                extent,
            } => (*reachable, way_in.clone(), reason.clone(), *extent),
            Seen::Inside { opens, reason } => match before {
                Some(row) if row.reachable && row.extent == Some(ReachExtent::Internet) => {
                    (false, None, moved_inside(address, reason), None)
                }
                // Recorded as not reachable without ever having been open
                // from the internet: an earlier version did that for being
                // private, or it broke while it was for a network only. It
                // opens for the people it is for, so it is no outage.
                Some(row) if *opens && !row.reachable && !row.broke_for_the_internet() => {
                    never_outside.push(address.clone());
                    continue;
                }
                _ => continue,
            },
            // An address never recorded was never given a way in. One that
            // was recorded had one, and no longer has.
            Seen::NothingSetUp { reason } if before.is_some() => {
                (false, None, reason.clone(), None)
            }
            Seen::NothingSetUp { .. } | Seen::Undecided => continue,
        };
        if let Some(row) = before.filter(|b| b.reachable == reachable) {
            if let Some(extent) = extent.filter(|_| reachable && row.extent != extent) {
                mark.push((address.clone(), extent));
                after.insert(
                    address.clone(),
                    Recorded {
                        extent: Some(extent),
                        ..row
                    },
                );
            }
            continue;
        }
        let breaks = before.is_some_and(|b| b.reachable) && !reachable;
        if breaks && !confirmed(address) {
            unconfirmed.push(address.clone());
            continue;
        }
        let from = before.map(|b| b.reachable);
        // A break keeps who the address was open to: what it lost.
        let extent = extent.or_else(|| before.filter(|_| breaks).and_then(|b| b.extent));
        after.insert(
            address.clone(),
            Recorded {
                from,
                reachable,
                extent,
            },
        );
        changes.push(Change {
            address: address.clone(),
            from,
            reachable,
            way_in,
            reason,
            extent,
        });
    }
    let missing: Vec<String> = recorded
        .keys()
        .filter(|address| !seen.contains_key(*address))
        .cloned()
        .collect();
    let forget_postponed = !may_forget && !missing.is_empty();
    let mut forget = if may_forget { missing } else { Vec::new() };
    forget.append(&mut never_outside);
    for address in &forget {
        after.remove(address);
    }

    let was_broken = recorded.values().any(|r| r.broke());
    let is_broken = after.values().any(|r| r.broke());
    let episode = match (was_broken, is_broken) {
        (false, true) => changes
            .iter()
            .find(|c| c.from == Some(true) && !c.reachable)
            .map_or(Episode::Unchanged, |change| Episode::Opened {
                address: change.address.clone(),
                reason: change.reason.clone(),
                another_is_reachable: after.values().any(|r| r.reachable),
            }),
        (true, false) => Episode::Closed,
        _ => Episode::Unchanged,
    };
    Plan {
        changes,
        forget,
        mark,
        unconfirmed,
        forget_postponed,
        episode,
        after,
    }
}

/// Why an address that was open from the internet no longer is, when DNS now
/// points it inside.
fn moved_inside(address: &str, reason: &str) -> String {
    format!(
        "{address} was open from the internet, and the DNS this server sees now gives it no \
         public address. {reason}"
    )
}

/// What the alarm of an environment should be, from what is recorded: used
/// when it is not known to match (after a start, a failed or held-back
/// alarm call), so an outage is never left without its alarm, nor a
/// recovered address with one.
pub(crate) fn standing(
    after: &BTreeMap<String, Recorded>,
    seen: &BTreeMap<String, Seen>,
) -> Episode {
    let Some((address, broken)) = after.iter().find(|(_, recorded)| recorded.broke()) else {
        return Episode::Closed;
    };
    let reason = match seen.get(address) {
        Some(Seen::Settled { reason, .. } | Seen::NothingSetUp { reason }) => reason.clone(),
        Some(Seen::Inside { reason, .. }) if broken.broke_for_the_internet() => {
            moved_inside(address, reason)
        }
        // It only ever opened inside: nothing was lost for the internet.
        Some(Seen::Inside { reason, .. }) => reason.clone(),
        Some(Seen::Undecided) | None => format!("{address} was reachable and no longer is."),
    };
    Episode::Opened {
        address: address.clone(),
        reason,
        another_is_reachable: after.values().any(|recorded| recorded.reachable),
    }
}

/// The environment a judgment is about, as the alarm names it.
#[derive(Debug, Clone)]
pub struct TransitionScope {
    pub project_id: i32,
    pub project_slug: String,
    pub environment_id: i32,
    pub environment_name: String,
    /// The deployment visitors would get, when there is one.
    pub deployment_id: Option<i32>,
    /// Whether anything is deployed to it. With nothing deployed there is no
    /// route to judge.
    pub deployed: bool,
    /// When the environment's addresses were read for this judgment, before
    /// any of them was checked. It orders the judgments of an environment.
    pub gathered_at: Instant,
}

#[derive(Debug, Error)]
pub enum TransitionError {
    #[error(
        "Failed to record the reachability transitions of environment {environment_id}: {source}"
    )]
    Database {
        environment_id: i32,
        #[source]
        source: DbErr,
    },
    #[error(
        "Failed to raise the alarm for {address} of environment {environment_id} becoming \
         unreachable: {source}"
    )]
    OpenAlarm {
        environment_id: i32,
        address: String,
        #[source]
        source: AlarmError,
    },
    #[error(
        "Failed to close the unreachable-address alarm of environment {environment_id} \
         (project {project_id}): {source}"
    )]
    CloseAlarm {
        project_id: i32,
        environment_id: i32,
        #[source]
        source: AlarmError,
    },
    #[error(
        "The unreachable-address alarm of environment {environment_id} was interrupted before \
         it was opened or closed: {source}"
    )]
    AlarmInterrupted {
        environment_id: i32,
        #[source]
        source: tokio::task::JoinError,
    },
    #[error(
        "Failed to close the unreachable-address alarms of the environments that were deleted: \
         {source}"
    )]
    CloseDeletedAlarms {
        #[source]
        source: AlarmError,
    },
}

/// Where the alarm goes. A trait so the recorder is tested without the alarm
/// store.
#[async_trait]
pub trait RouteAlarms: Send + Sync {
    /// Tell the operator an address that was reachable no longer is. Asked
    /// again for the same outage after a restart or a failure, so it must
    /// not raise a second alarm while one is open.
    ///
    /// `Ok(true)` when an alarm now stands for the outage; `Ok(false)` when
    /// it was held back (the alarm cooldown) and has to be asked again.
    async fn open(
        &self,
        scope: &TransitionScope,
        address: &str,
        reason: &str,
        another_is_reachable: bool,
    ) -> Result<bool, TransitionError>;

    /// Every broken address of the environment is reachable again. A no-op
    /// when no alarm is open.
    async fn close(&self, project_id: i32, environment_id: i32) -> Result<(), TransitionError>;

    /// The environment was deleted: close its alarm, unless it has been
    /// restored since. Its deletion can be heard late, and by then the
    /// alarm may be about an outage of the restored environment.
    async fn close_if_deleted(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<(), TransitionError>;

    /// Close the alarms left open about environments that are gone (deleted,
    /// or removed with their project), and say how many: nothing judges
    /// such an environment again, so nothing else would ever close them.
    async fn close_of_deleted_environments(&self) -> Result<usize, TransitionError>;
}

/// [`RouteAlarms`] on the alarm service: one open `address_unreachable`
/// alarm per environment, retried over a database failure.
pub struct AlarmServiceRouteAlarms {
    alarms: Arc<AlarmService>,
    retry: RetryConfig,
}

impl AlarmServiceRouteAlarms {
    pub fn new(alarms: Arc<AlarmService>) -> Self {
        Self {
            alarms,
            retry: RetryConfig::new(ALARM_ATTEMPTS),
        }
    }
}

fn is_transient(error: &AlarmError) -> bool {
    matches!(error, AlarmError::Database { .. })
}

/// Longest alarm title the alarm store takes (`alarms.title`), in characters.
const ALARM_TITLE_MAX: usize = 255;

/// The title of the alarm: the address, cut short when it is one of the
/// longest hostnames there can be, so it fits the alarm store. The message
/// and the metadata keep the whole address.
pub(crate) fn alarm_title(address: &str) -> String {
    const REST: &str = " is not reachable";
    let room = ALARM_TITLE_MAX - REST.len();
    if address.chars().count() <= room {
        return format!("{address}{REST}");
    }
    let start: String = address.chars().take(room - 1).collect();
    format!("{start}…{REST}")
}

/// The alarm an unreachable address raises.
pub(crate) fn alarm_request(
    scope: &TransitionScope,
    address: &str,
    reason: &str,
    another_is_reachable: bool,
) -> FireAlarmRequest {
    let rest = if another_is_reachable {
        "Another address of the environment is still reachable."
    } else {
        "No address of the environment is reachable now."
    };
    FireAlarmRequest {
        project_id: Some(scope.project_id),
        environment_id: Some(scope.environment_id),
        // For the record. The alarm's cooldown is the environment's,
        // whichever deployment is live.
        deployment_id: scope.deployment_id,
        container_id: None,
        service_id: None,
        alarm_type: AlarmType::AddressUnreachable,
        severity: if another_is_reachable {
            AlarmSeverity::Warning
        } else {
            AlarmSeverity::Critical
        },
        title: alarm_title(address),
        message: format!(
            "{address} ({} / {}) was reachable and no longer is: {reason} {rest} This is about \
             the route to the app, not the app: its uptime monitor says whether it answers. \
             Open Domains to see each address.",
            scope.project_slug, scope.environment_name
        ),
        metadata: Some(serde_json::json!({
            "address": address,
            "episode": super::environment_address::episode_key(scope.environment_id),
        })),
    }
}

#[async_trait]
impl RouteAlarms for AlarmServiceRouteAlarms {
    async fn open(
        &self,
        scope: &TransitionScope,
        address: &str,
        reason: &str,
        another_is_reachable: bool,
    ) -> Result<bool, TransitionError> {
        let request = alarm_request(scope, address, reason, another_is_reachable);
        self.retry
            .retry_if(
                || {
                    let request = request.clone();
                    async move {
                        // Already told, and still open (acknowledged counts):
                        // the same outage is not raised twice.
                        if self
                            .alarms
                            .has_open_environment_alarm(
                                scope.project_id,
                                scope.environment_id,
                                AlarmType::AddressUnreachable,
                            )
                            .await?
                        {
                            return Ok(true);
                        }
                        // `None` is the alarm cooldown: an earlier outage of
                        // this environment was raised minutes ago and has
                        // since been resolved. This one still has no alarm.
                        Ok(self.alarms.fire_alarm(request).await?.is_some())
                    }
                },
                is_transient,
            )
            .await
            .map_err(|source| TransitionError::OpenAlarm {
                environment_id: scope.environment_id,
                address: address.to_string(),
                source,
            })
    }

    async fn close(&self, project_id: i32, environment_id: i32) -> Result<(), TransitionError> {
        self.retry
            .retry_if(
                || async move {
                    self.alarms
                        .resolve_environment_alarms(
                            project_id,
                            environment_id,
                            AlarmType::AddressUnreachable,
                        )
                        .await
                },
                is_transient,
            )
            .await
            .map(|_| ())
            .map_err(|source| TransitionError::CloseAlarm {
                project_id,
                environment_id,
                source,
            })
    }

    async fn close_if_deleted(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<(), TransitionError> {
        self.retry
            .retry_if(
                || async move {
                    self.alarms
                        .resolve_alarms_of_environment_if_gone(
                            project_id,
                            environment_id,
                            AlarmType::AddressUnreachable,
                        )
                        .await
                },
                is_transient,
            )
            .await
            .map(|_| ())
            .map_err(|source| TransitionError::CloseAlarm {
                project_id,
                environment_id,
                source,
            })
    }

    async fn close_of_deleted_environments(&self) -> Result<usize, TransitionError> {
        self.retry
            .retry_if(
                || async move {
                    self.alarms
                        .resolve_alarms_of_gone_environments(AlarmType::AddressUnreachable)
                        .await
                },
                is_transient,
            )
            .await
            .map(|closed| closed.len())
            .map_err(|source| TransitionError::CloseDeletedAlarms { source })
    }
}

#[derive(Default)]
struct Memory {
    /// What the last judgment of each environment said and when, once it was
    /// written and its alarm matched: the same answer again needs no
    /// database, for [`REVISIT_AFTER`].
    last: HashMap<i32, (Instant, BTreeMap<String, Seen>)>,
    /// When an address was first seen not reachable after being reachable.
    /// Kept [`SUSPECT_KEPT`] at most, and [`MAX_REMEMBERED`] entries.
    suspects: HashMap<(i32, String), Instant>,
    /// Environments whose alarm is known to match what is recorded.
    alarm_matches: HashSet<i32>,
    /// When history beyond the retention was last removed.
    pruned_at: Option<Instant>,
    /// The lock that gives one judgment of an environment its turn, from
    /// the write to its alarm. [`MAX_REMEMBERED`] entries.
    turns: HashMap<i32, Arc<tokio::sync::Mutex<()>>>,
    /// When the addresses of the newest judgment taken for an environment
    /// were read. [`MAX_REMEMBERED`] entries.
    newest: HashMap<i32, Instant>,
    /// When the last judgment of an environment began to be written. A
    /// judgment whose addresses were read before that may not forget a
    /// recorded address. Dropped together with `newest`.
    written: HashMap<i32, Instant>,
    /// When `newest` and `written` were last dropped for being full. A
    /// judgment whose addresses were read before that is one they no longer
    /// order, and is dropped.
    order_floor: Option<Instant>,
}

impl Memory {
    /// Note the newest reading of an environment's addresses taken. A
    /// judgment made from an older one is dropped.
    fn note_newest(&mut self, environment_id: i32, at: Instant) {
        if self.newest.len() >= MAX_REMEMBERED && !self.newest.contains_key(&environment_id) {
            // The order is forgotten for every environment at once. A
            // judgment still under way somewhere was made before this
            // moment: it is dropped when it arrives, as one that might be
            // older than what was recorded since, and the next one counts.
            self.newest.clear();
            self.written.clear();
            self.order_floor = Some(Instant::now());
        }
        self.newest.insert(environment_id, at);
    }
}

/// Records transitions and drives the alarm; see the module documentation.
pub struct ReachabilityTransitions {
    db: Arc<DatabaseConnection>,
    alarms: Arc<dyn RouteAlarms>,
    confirm_after: Duration,
    revisit_after: Duration,
    suspect_kept: Duration,
    memory: Mutex<Memory>,
    /// Held while history beyond the retention is removed, so judgments of
    /// several environments do not all run that removal at once.
    pruning: tokio::sync::Mutex<()>,
}

impl ReachabilityTransitions {
    pub fn new(db: Arc<DatabaseConnection>, alarms: Arc<dyn RouteAlarms>) -> Self {
        Self {
            db,
            alarms,
            confirm_after: CONFIRM_AFTER,
            revisit_after: REVISIT_AFTER,
            suspect_kept: SUSPECT_KEPT,
            memory: Mutex::new(Memory::default()),
            pruning: tokio::sync::Mutex::new(()),
        }
    }

    /// Record a break as soon as it has been seen for `confirm_after`.
    pub fn with_confirm_after(mut self, confirm_after: Duration) -> Self {
        self.confirm_after = confirm_after;
        self
    }

    #[cfg(test)]
    fn with_revisit_after(mut self, revisit_after: Duration) -> Self {
        self.revisit_after = revisit_after;
        self
    }

    #[cfg(test)]
    fn with_suspect_kept(mut self, suspect_kept: Duration) -> Self {
        self.suspect_kept = suspect_kept;
        self
    }

    /// Take in one judgment of an environment's addresses. Never fails the
    /// caller: a failure is logged, and the next judgment tries again.
    ///
    /// `false` when the judgment was dropped for being made from an older
    /// reading of the addresses than the last one taken: what it says must
    /// not be kept anywhere else either.
    pub async fn observe(
        &self,
        scope: &TransitionScope,
        addresses: &[AddressReachability],
    ) -> bool {
        match self.record(scope, addresses).await {
            Ok(taken) => taken,
            Err(error) => {
                error!(
                    project_id = scope.project_id,
                    environment_id = scope.environment_id,
                    %error,
                    "could not record whether the environment's addresses are reachable"
                );
                true
            }
        }
    }

    pub(crate) async fn record(
        &self,
        scope: &TransitionScope,
        addresses: &[AddressReachability],
    ) -> Result<bool, TransitionError> {
        let environment_id = scope.environment_id;
        let seen = seen(addresses, scope.deployed);
        // When this judgment was made. Waiting for a turn or for the
        // database must not age a suspected break into a confirmed one.
        let observed = Instant::now();
        // One judgment of an environment at a time, from the write to its
        // alarm: two that overlap (a deployment going live during a monitor
        // check) would otherwise both raise the alarm of one outage, or
        // raise it after a newer judgment had closed it. Every judgment
        // waits for its turn, the one that says what is remembered too:
        // compared before, it would be dropped against an answer the
        // judgment holding the turn is about to replace.
        let turn = self.turn(environment_id).lock_owned().await;
        if self.superseded(environment_id, scope.gathered_at) {
            debug!(
                environment_id,
                "a judgment made from an older reading of the addresses than the last one \
                 taken is dropped"
            );
            return Ok(false);
        }
        if self.unchanged(environment_id, &seen) {
            return Ok(true);
        }
        // Before anything that can fail: an address seen reachable in
        // between is not one that stayed broken.
        self.drop_suspicions_not_seen(environment_id, &seen);
        let confirm_after = self.confirm_after;
        let suspected_since: HashMap<String, Instant> = self
            .memory
            .lock()
            .map(|memory| {
                memory
                    .suspects
                    .iter()
                    .filter(|((id, _), _)| *id == environment_id)
                    .map(|((_, address), since)| (address.clone(), *since))
                    .collect()
            })
            .unwrap_or_default();
        let confirmed = |address: &str| {
            suspected_since
                .get(address)
                .is_some_and(|since| observed.saturating_duration_since(*since) >= confirm_after)
        };

        // Nothing is remembered from here until the alarm stands. A caller
        // that gives up while the write or the alarm is under way (the
        // deployment path does, after a timeout) can leave a change that
        // was committed and never answered for: with nothing remembered,
        // the next judgment reads the recorded state and sets the alarm
        // right, even when it has nothing to change itself.
        let alarm_matched = self.forget(environment_id);
        let may_forget = self.begin_write(environment_id, scope.gathered_at);
        let plan = self
            .write(environment_id, &seen, confirmed, may_forget)
            .await
            .map_err(|source| TransitionError::Database {
                environment_id,
                source,
            })?;

        for change in &plan.changes {
            info!(
                environment_id,
                address = %change.address,
                from = change.from.map(state_name).unwrap_or("none"),
                to = state_name(change.reachable),
                reason = %change.reason,
                "an address changed between reachable and not reachable"
            );
        }
        if let Episode::Opened {
            address, reason, ..
        } = &plan.episode
        {
            warn!(
                environment_id,
                %address,
                %reason,
                "an address that was reachable is not reachable any more"
            );
        }
        self.note_suspects(environment_id, &plan, observed);
        // The change itself, or, when the alarm is not known to match what
        // is recorded, whatever the recorded state asks for.
        let wanted = match &plan.episode {
            Episode::Unchanged if alarm_matched => Episode::Unchanged,
            Episode::Unchanged => standing(&plan.after, &seen),
            changed => changed.clone(),
        };
        let (stands, _turn) = self.settle_alarm(scope, wanted, turn).await?;
        if stands {
            self.remember(environment_id, seen, &plan);
        } else {
            debug!(
                environment_id,
                "the alarm for an unreachable address is held back by the alarm cooldown; \
                 asking again at the next check"
            );
        }
        self.prune_if_due().await;
        Ok(true)
    }

    /// Open or close the alarm, and say whether it now stands as `wanted`
    /// asks (`false`: held back, ask again).
    ///
    /// It runs in a task of its own, with the environment's turn, so that
    /// a caller giving up does not stop it half way: the alarm store sends
    /// the notification of an alarm after it stores it, and the next
    /// judgment, finding the alarm stored, would not ask again. The task
    /// ends with the alarm call, which is bounded by its retries. The turn
    /// comes back with the answer.
    async fn settle_alarm(
        &self,
        scope: &TransitionScope,
        wanted: Episode,
        turn: tokio::sync::OwnedMutexGuard<()>,
    ) -> Result<(bool, tokio::sync::OwnedMutexGuard<()>), TransitionError> {
        if wanted == Episode::Unchanged {
            return Ok((true, turn));
        }
        let alarms = Arc::clone(&self.alarms);
        let scope = scope.clone();
        let environment_id = scope.environment_id;
        let task = tokio::spawn(async move {
            let stands = match &wanted {
                Episode::Unchanged => Ok(true),
                Episode::Opened {
                    address,
                    reason,
                    another_is_reachable,
                } => {
                    alarms
                        .open(&scope, address, reason, *another_is_reachable)
                        .await
                }
                Episode::Closed => alarms
                    .close(scope.project_id, scope.environment_id)
                    .await
                    .map(|()| true),
            };
            (stands, turn)
        });
        let (stands, turn) = task
            .await
            .map_err(|source| TransitionError::AlarmInterrupted {
                environment_id,
                source,
            })?;
        Ok((stands?, turn))
    }

    /// Whether a judgment was made from an older reading of the
    /// environment's addresses than the newest one taken. Its list of
    /// addresses may lack one added since, which it would then forget.
    fn superseded(&self, environment_id: i32, gathered_at: Instant) -> bool {
        let Ok(mut memory) = self.memory.lock() else {
            return false;
        };
        let before = |limit: Option<&Instant>| limit.is_some_and(|limit| gathered_at < *limit);
        if before(memory.newest.get(&environment_id)) || before(memory.order_floor.as_ref()) {
            return true;
        }
        memory.note_newest(environment_id, gathered_at);
        false
    }

    /// The environment was deleted: close the alarm open about its
    /// addresses, and take no judgment of it made before now.
    ///
    /// Nothing judges a deleted environment again, so its alarm would stay
    /// open until someone closed it by hand. It waits for the judgment
    /// under way, which may be raising that alarm, and one whose addresses
    /// were read before the deletion is dropped when it arrives: it is
    /// about an environment that no longer exists. An environment restored
    /// later is judged again from its next reading, and a deletion heard
    /// only after the restore leaves its alarm alone: the alarm store
    /// closes it only while the environment is still deleted.
    pub async fn environment_deleted(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<(), TransitionError> {
        let turn = self.turn(environment_id).lock_owned().await;
        if let Ok(mut memory) = self.memory.lock() {
            memory.last.remove(&environment_id);
            memory.alarm_matches.remove(&environment_id);
            memory.suspects.retain(|(id, _), _| *id != environment_id);
            memory.note_newest(environment_id, Instant::now());
        }
        let alarms = Arc::clone(&self.alarms);
        // In a task of its own, with the turn, like every alarm call: a
        // caller that gives up does not leave it half done.
        let task = tokio::spawn(async move {
            let closed = alarms.close_if_deleted(project_id, environment_id).await;
            drop(turn);
            closed
        });
        task.await
            .map_err(|source| TransitionError::AlarmInterrupted {
                environment_id,
                source,
            })?
    }

    /// Close the alarms left open about environments that are gone: the
    /// ones whose deletion this process never heard of (it was restarted
    /// before the deletion reached it), and the ones whose environment was
    /// removed with its project.
    pub async fn close_alarms_of_deleted_environments(&self) -> Result<usize, TransitionError> {
        self.alarms.close_of_deleted_environments().await
    }

    /// Close the alarm of every environment that is deleted from now on,
    /// after closing the ones deleted while nothing was listening. A
    /// project's environments are removed with it, after their deletion is
    /// announced: their alarms are closed once the project is gone.
    pub fn follow_deletions(self: Arc<Self>, mut jobs: Box<dyn temps_core::JobReceiver>) {
        tokio::spawn(async move {
            match self.close_alarms_of_deleted_environments().await {
                Ok(0) => {}
                Ok(closed) => info!(
                    closed,
                    "closed the unreachable-address alarms of environments that were deleted"
                ),
                Err(error) => warn!(%error, "could not close the alarms of deleted environments"),
            }
            loop {
                match jobs.recv().await {
                    Ok(temps_core::Job::EnvironmentDeleted(job)) => {
                        if let Err(error) = self
                            .environment_deleted(job.project_id, job.environment_id)
                            .await
                        {
                            error!(
                                project_id = job.project_id,
                                environment_id = job.environment_id,
                                %error,
                                "could not close the unreachable-address alarm of a deleted \
                                 environment"
                            );
                        }
                    }
                    Ok(temps_core::Job::ProjectDeleted(job)) => {
                        if let Err(error) = self.close_alarms_of_deleted_environments().await {
                            error!(
                                project_id = job.project_id,
                                %error,
                                "could not close the unreachable-address alarms of a deleted \
                                 project's environments"
                            );
                        }
                    }
                    Ok(_) => {}
                    Err(temps_core::QueueError::ChannelClosed) => break,
                    Err(error) => {
                        // Jobs were missed. The ones about deletions are
                        // made up for at the next start.
                        warn!(%error, "reachability missed jobs from the queue");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                }
            }
        });
    }

    /// Note that a judgment of the environment is being written, and say
    /// whether this one may forget recorded addresses it did not see: only
    /// when its addresses were read after the last judgment began to be
    /// written. Two checks can read the list in one order and take their
    /// turn in the other; the later reading is then the only one that knows
    /// an address is gone rather than new.
    fn begin_write(&self, environment_id: i32, gathered_at: Instant) -> bool {
        let Ok(mut memory) = self.memory.lock() else {
            return false;
        };
        // Read before the order was last dropped: nothing says what was
        // written since.
        let before_the_floor = memory.order_floor.is_some_and(|floor| gathered_at < floor);
        let may_forget = !before_the_floor
            && memory
                .written
                .get(&environment_id)
                .is_none_or(|written| gathered_at >= *written);
        memory.written.insert(environment_id, Instant::now());
        may_forget
    }

    /// Drop the suspected breaks of an environment that this judgment does
    /// not see as broken.
    fn drop_suspicions_not_seen(&self, environment_id: i32, seen: &BTreeMap<String, Seen>) {
        let Ok(mut memory) = self.memory.lock() else {
            return;
        };
        memory.suspects.retain(|(id, address), _| {
            *id != environment_id
                || matches!(
                    seen.get(address),
                    Some(
                        Seen::Settled {
                            reachable: false,
                            ..
                        } | Seen::NothingSetUp { .. }
                            | Seen::Inside { .. }
                    )
                )
        });
    }

    /// The lock that gives one judgment of an environment its turn.
    fn turn(&self, environment_id: i32) -> Arc<tokio::sync::Mutex<()>> {
        let Ok(mut memory) = self.memory.lock() else {
            return Arc::default();
        };
        if memory.turns.len() >= MAX_REMEMBERED {
            // Keep only the ones a judgment holds or waits for.
            memory.turns.retain(|_, turn| Arc::strong_count(turn) > 1);
        }
        memory.turns.entry(environment_id).or_default().clone()
    }

    fn unchanged(&self, environment_id: i32, seen: &BTreeMap<String, Seen>) -> bool {
        let revisit_after = self.revisit_after;
        self.memory
            .lock()
            .map(|memory| {
                memory
                    .last
                    .get(&environment_id)
                    .is_some_and(|(at, last)| last == seen && at.elapsed() < revisit_after)
            })
            .unwrap_or(false)
    }

    /// Drop what is remembered of an environment, so its next judgment
    /// reads the recorded state and sets the alarm right. Says whether the
    /// alarm was known to match what is recorded.
    fn forget(&self, environment_id: i32) -> bool {
        let Ok(mut memory) = self.memory.lock() else {
            return false;
        };
        memory.last.remove(&environment_id);
        memory.alarm_matches.remove(&environment_id)
    }

    /// Remove history beyond the retention for every environment, at most
    /// once every [`PRUNE_EVERY`]. Never the newest row of an address: that
    /// one is its current state. A failure, or a caller that gave up while
    /// it ran, leaves it due, and the next write tries again. One removal
    /// at a time: a judgment that finds one running leaves it to that one.
    async fn prune_if_due(&self) {
        let Ok(_pruning) = self.pruning.try_lock() else {
            return;
        };
        let due = self
            .memory
            .lock()
            .map(|memory| {
                memory
                    .pruned_at
                    .is_none_or(|at| at.elapsed() >= PRUNE_EVERY)
            })
            .unwrap_or(false);
        if !due {
            return;
        }
        let pruned = self
            .db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "DELETE FROM reachability_transitions t \
                 WHERE t.at < now() - make_interval(days => $1) \
                   AND EXISTS ( \
                     SELECT 1 FROM reachability_transitions newer \
                     WHERE newer.environment_id = t.environment_id \
                       AND newer.address = t.address \
                       AND (newer.at, newer.id) > (t.at, t.id))",
                [(TRANSITION_RETENTION_DAYS as i32).into()],
            ))
            .await;
        match pruned {
            Ok(result) => {
                if result.rows_affected() > 0 {
                    debug!(
                        rows = result.rows_affected(),
                        retention_days = TRANSITION_RETENTION_DAYS,
                        "removed reachability history beyond its retention"
                    );
                }
                if let Ok(mut memory) = self.memory.lock() {
                    memory.pruned_at = Some(Instant::now());
                }
            }
            Err(error) => warn!(
                %error,
                "could not remove reachability history beyond its retention; trying again \
                 at the next change"
            ),
        }
    }

    /// Note the breaks this judgment suspects and has not confirmed, and
    /// drop the suspicions it no longer holds.
    fn note_suspects(&self, environment_id: i32, plan: &Plan, observed: Instant) {
        let Ok(mut memory) = self.memory.lock() else {
            return;
        };
        let suspect_kept = self.suspect_kept;
        // This environment keeps only what is still unconfirmed; any other
        // keeps its suspicion for a day, in case it is never judged again.
        memory.suspects.retain(|(id, address), since| {
            since.elapsed() < suspect_kept
                && (*id != environment_id || plan.unconfirmed.iter().any(|a| a == address))
        });
        if memory.suspects.len() >= MAX_REMEMBERED {
            memory.suspects.clear();
        }
        for address in &plan.unconfirmed {
            memory
                .suspects
                .entry((environment_id, address.clone()))
                .or_insert(observed);
        }
    }

    /// The judgment is written and its alarm stands: the same answer again
    /// needs no database.
    fn remember(&self, environment_id: i32, seen: BTreeMap<String, Seen>, plan: &Plan) {
        let Ok(mut memory) = self.memory.lock() else {
            return;
        };
        if memory.last.len() >= MAX_REMEMBERED || memory.alarm_matches.len() >= MAX_REMEMBERED {
            memory.last.clear();
            memory.alarm_matches.clear();
        }
        memory.alarm_matches.insert(environment_id);
        if plan.unconfirmed.is_empty() && !plan.forget_postponed {
            memory.last.insert(environment_id, (Instant::now(), seen));
        } else {
            // Asked again on the next judgment: to confirm the break, or to
            // forget an address this one could not say is gone.
            memory.last.remove(&environment_id);
            debug!(
                environment_id,
                addresses = ?plan.unconfirmed,
                forget_postponed = plan.forget_postponed,
                "the next check decides: a break to confirm, or an address to forget"
            );
        }
    }

    /// Read what is recorded, write what the judgment changes, and return
    /// the plan that was written. One transaction under the environment's
    /// advisory lock, so a change is written once however many judgments see
    /// it at the same time.
    async fn write(
        &self,
        environment_id: i32,
        seen: &BTreeMap<String, Seen>,
        confirmed: impl Fn(&str) -> bool,
        may_forget: bool,
    ) -> Result<Plan, DbErr> {
        let txn = self.db.begin().await?;
        txn.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT pg_advisory_xact_lock($1, $2)",
            [LOCK_CLASS.into(), environment_id.into()],
        ))
        .await?;
        let rows = txn
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT DISTINCT ON (address) id, address, from_state, state, extent \
                 FROM reachability_transitions \
                 WHERE environment_id = $1 \
                 ORDER BY address, at DESC, id DESC",
                [environment_id.into()],
            ))
            .await?;
        let mut recorded = BTreeMap::new();
        let mut newest_rows = HashMap::new();
        for row in rows {
            let address: String = row.try_get("", "address")?;
            let from: Option<String> = row.try_get("", "from_state")?;
            let state: String = row.try_get("", "state")?;
            let extent: Option<String> = row.try_get("", "extent")?;
            newest_rows.insert(address.clone(), row.try_get::<i64>("", "id")?);
            recorded.insert(
                address,
                Recorded {
                    from: from.map(|state| state == REACHABLE),
                    reachable: state == REACHABLE,
                    extent: extent.as_deref().and_then(ReachExtent::parse),
                },
            );
        }

        let plan = plan_in_order(&recorded, seen, confirmed, may_forget);
        for change in &plan.changes {
            // `clock_timestamp()`, the moment the row is written: `now()` is
            // when the transaction began, so a judgment that waited for the
            // lock would record an earlier time than the one it waited for,
            // and the newest row would not be the current state.
            txn.execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "INSERT INTO reachability_transitions \
                 (environment_id, address, way_in, from_state, state, reason, extent, at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, clock_timestamp())",
                [
                    environment_id.into(),
                    change.address.clone().into(),
                    change.way_in.clone().into(),
                    change.from.map(state_name).into(),
                    state_name(change.reachable).into(),
                    change.reason.clone().into(),
                    change.extent.map(ReachExtent::as_str).into(),
                ],
            ))
            .await?;
        }
        // Once per address, the first time it is judged open by a version
        // that records who to.
        for (address, extent) in &plan.mark {
            let Some(id) = newest_rows.get(address) else {
                continue;
            };
            txn.execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE reachability_transitions SET extent = $2 WHERE id = $1",
                [(*id).into(), extent.as_str().into()],
            ))
            .await?;
        }
        // As many statements as addresses the environment lost: a handful.
        for address in &plan.forget {
            txn.execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "DELETE FROM reachability_transitions \
                 WHERE environment_id = $1 AND address = $2",
                [environment_id.into(), address.clone().into()],
            ))
            .await?;
        }
        txn.commit().await?;
        Ok(plan)
    }
}

fn state_name(reachable: bool) -> &'static str {
    if reachable {
        REACHABLE
    } else {
        NOT_REACHABLE
    }
}

#[cfg(test)]
mod tests;
