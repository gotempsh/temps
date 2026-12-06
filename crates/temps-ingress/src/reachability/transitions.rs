// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! "Can visitors get to it?" as a status of its own.
//!
//! The uptime monitor of an environment asks this server's own proxy whether
//! the app answers, so a broken route (DNS, a tunnel, a certificate) no
//! longer shows as the app being down. It is said here instead:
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
//! The alarm follows what is recorded, not the moment it changed: when
//! opening or closing it fails, is held back by the alarm cooldown, or the
//! server stops between the two, the next judgment sets it right.
//!
//! Cost: one comparison in memory per judgment. The database is read once per
//! environment after a start and once a day ([`REVISIT_AFTER`]), and written
//! only when a state changes, so the table grows with changes, not with
//! checks. History beyond [`TRANSITION_RETENTION_DAYS`] is removed once a
//! day for every environment. The memory is bounded by [`MAX_REMEMBERED`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, Statement, TransactionTrait,
};
use temps_alarms::{AlarmError, AlarmService, AlarmSeverity, AlarmType, FireAlarmRequest};
use temps_core::environment_address::{ReachSummary, ReachSummaryState};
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
pub fn summarize(addresses: &[AddressReachability]) -> Option<ReachSummary> {
    if addresses.is_empty() {
        return None;
    }
    let outward: Vec<&AddressReachability> = addresses
        .iter()
        .filter(|a| !is_local_only(&a.address))
        .collect();
    if outward.is_empty() {
        return Some(ReachSummary {
            state: ReachSummaryState::LocalOnly,
            reachable: 0,
            total: addresses.len() as u32,
            reason: addresses.first().map(|a| a.reason.clone()),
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
    } else if broken.is_some() {
        ReachSummaryState::NotReachable
    } else {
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
    })
}

/// One address as a judgment left it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Seen {
    /// A way in was set up, and it works or it does not.
    Settled {
        reachable: bool,
        way_in: Option<String>,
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
                },
                ReachState::NotReachable if a.nothing_set_up && !deployed => return None,
                ReachState::NotReachable if a.nothing_set_up => Seen::NothingSetUp {
                    reason: a.reason.clone(),
                },
                ReachState::NotReachable => Seen::Settled {
                    reachable: false,
                    way_in: a.way_in.clone(),
                    reason: a.reason.clone(),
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
}

impl Recorded {
    /// It was reachable and no longer is: the condition the alarm is about.
    fn broke(self) -> bool {
        self.from == Some(true) && !self.reachable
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
    /// Recorded addresses the environment no longer has a way in for.
    pub forget: Vec<String>,
    /// Addresses seen not reachable for the first time: asked again before
    /// anything is recorded.
    pub unconfirmed: Vec<String>,
    pub episode: Episode,
    /// The recorded state once the plan is written.
    pub after: BTreeMap<String, Recorded>,
}

/// Decide what one judgment changes. `confirmed` says whether a break of the
/// named address has been seen for long enough to record.
pub(crate) fn plan(
    recorded: &BTreeMap<String, Recorded>,
    seen: &BTreeMap<String, Seen>,
    confirmed: impl Fn(&str) -> bool,
) -> Plan {
    let mut after = recorded.clone();
    let mut changes = Vec::new();
    let mut unconfirmed = Vec::new();
    for (address, seen) in seen {
        let before = recorded.get(address).copied();
        let (reachable, way_in, reason) = match seen {
            Seen::Settled {
                reachable,
                way_in,
                reason,
            } => (*reachable, way_in.clone(), reason),
            // An address never recorded was never given a way in. One that
            // was recorded had one, and no longer has.
            Seen::NothingSetUp { reason } if before.is_some() => (false, None, reason),
            Seen::NothingSetUp { .. } | Seen::Undecided => continue,
        };
        if before.is_some_and(|b| b.reachable == reachable) {
            continue;
        }
        let breaks = before.is_some_and(|b| b.reachable) && !reachable;
        if breaks && !confirmed(address) {
            unconfirmed.push(address.clone());
            continue;
        }
        let from = before.map(|b| b.reachable);
        after.insert(address.clone(), Recorded { from, reachable });
        changes.push(Change {
            address: address.clone(),
            from,
            reachable,
            way_in,
            reason: reason.clone(),
        });
    }
    let forget: Vec<String> = recorded
        .keys()
        .filter(|address| !seen.contains_key(*address))
        .cloned()
        .collect();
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
        unconfirmed,
        episode,
        after,
    }
}

/// What the alarm of an environment should be, from what is recorded: used
/// when it is not known to match (after a start, a failed or held-back
/// alarm call), so an outage is never left without its alarm, nor a
/// recovered address with one.
pub(crate) fn standing(
    after: &BTreeMap<String, Recorded>,
    seen: &BTreeMap<String, Seen>,
) -> Episode {
    let Some((address, _)) = after.iter().find(|(_, recorded)| recorded.broke()) else {
        return Episode::Closed;
    };
    let reason = match seen.get(address) {
        Some(Seen::Settled { reason, .. } | Seen::NothingSetUp { reason }) => reason.clone(),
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
    async fn close(&self, scope: &TransitionScope) -> Result<(), TransitionError>;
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
        // Its own cooldown bucket per environment, not one per project.
        deployment_id: scope.deployment_id,
        container_id: None,
        service_id: None,
        alarm_type: AlarmType::AddressUnreachable,
        severity: if another_is_reachable {
            AlarmSeverity::Warning
        } else {
            AlarmSeverity::Critical
        },
        title: format!("{address} is not reachable"),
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

    async fn close(&self, scope: &TransitionScope) -> Result<(), TransitionError> {
        self.retry
            .retry_if(
                || async move {
                    self.alarms
                        .resolve_environment_alarms(
                            scope.project_id,
                            scope.environment_id,
                            AlarmType::AddressUnreachable,
                        )
                        .await
                },
                is_transient,
            )
            .await
            .map(|_| ())
            .map_err(|source| TransitionError::CloseAlarm {
                project_id: scope.project_id,
                environment_id: scope.environment_id,
                source,
            })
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
}

/// Records transitions and drives the alarm; see the module documentation.
pub struct ReachabilityTransitions {
    db: Arc<DatabaseConnection>,
    alarms: Arc<dyn RouteAlarms>,
    confirm_after: Duration,
    revisit_after: Duration,
    suspect_kept: Duration,
    memory: Mutex<Memory>,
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
    pub async fn observe(&self, scope: &TransitionScope, addresses: &[AddressReachability]) {
        if let Err(error) = self.record(scope, addresses).await {
            error!(
                project_id = scope.project_id,
                environment_id = scope.environment_id,
                %error,
                "could not record whether the environment's addresses are reachable"
            );
        }
    }

    pub(crate) async fn record(
        &self,
        scope: &TransitionScope,
        addresses: &[AddressReachability],
    ) -> Result<(), TransitionError> {
        let environment_id = scope.environment_id;
        let seen = seen(addresses, scope.deployed);
        if self.unchanged(environment_id, &seen) {
            return Ok(());
        }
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
                .is_some_and(|since| since.elapsed() >= confirm_after)
        };

        let plan = self
            .write(environment_id, &seen, confirmed)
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
        // The change itself, or, when the alarm is not known to match what
        // is recorded, whatever the recorded state asks for.
        let wanted = match &plan.episode {
            Episode::Unchanged if self.alarm_matches(environment_id) => Episode::Unchanged,
            Episode::Unchanged => standing(&plan.after, &seen),
            changed => changed.clone(),
        };
        self.remember(environment_id, seen, &plan);
        self.prune_if_due().await;

        let settled = match &wanted {
            Episode::Unchanged => return Ok(()),
            Episode::Opened {
                address,
                reason,
                another_is_reachable,
            } => {
                self.alarms
                    .open(scope, address, reason, *another_is_reachable)
                    .await
            }
            Episode::Closed => self.alarms.close(scope).await.map(|()| true),
        };
        match settled {
            Ok(true) => {
                self.set_alarm_matches(environment_id, true);
                Ok(())
            }
            Ok(false) => {
                debug!(
                    environment_id,
                    "the alarm for an unreachable address is held back by the alarm cooldown; \
                     asking again at the next check"
                );
                self.set_alarm_matches(environment_id, false);
                Ok(())
            }
            Err(error) => {
                self.set_alarm_matches(environment_id, false);
                Err(error)
            }
        }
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

    fn alarm_matches(&self, environment_id: i32) -> bool {
        self.memory
            .lock()
            .map(|memory| memory.alarm_matches.contains(&environment_id))
            .unwrap_or(false)
    }

    /// Note whether the environment's alarm matches what is recorded. While
    /// it does not, the remembered answer is dropped so the next judgment
    /// comes back to set it right.
    fn set_alarm_matches(&self, environment_id: i32, matches: bool) {
        let Ok(mut memory) = self.memory.lock() else {
            return;
        };
        if matches {
            memory.alarm_matches.insert(environment_id);
        } else {
            memory.alarm_matches.remove(&environment_id);
            memory.last.remove(&environment_id);
        }
    }

    /// Remove history beyond the retention for every environment, at most
    /// once every [`PRUNE_EVERY`]. Never the newest row of an address: that
    /// one is its current state. A failure is tried again at the next write.
    async fn prune_if_due(&self) {
        let due = self
            .memory
            .lock()
            .map(|mut memory| {
                let due = memory
                    .pruned_at
                    .is_none_or(|at| at.elapsed() >= PRUNE_EVERY);
                if due {
                    memory.pruned_at = Some(Instant::now());
                }
                due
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
            Ok(result) if result.rows_affected() > 0 => debug!(
                rows = result.rows_affected(),
                retention_days = TRANSITION_RETENTION_DAYS,
                "removed reachability history beyond its retention"
            ),
            Ok(_) => {}
            Err(error) => {
                warn!(
                    %error,
                    "could not remove reachability history beyond its retention; trying again \
                     at the next change"
                );
                if let Ok(mut memory) = self.memory.lock() {
                    memory.pruned_at = None;
                }
            }
        }
    }

    fn remember(&self, environment_id: i32, seen: BTreeMap<String, Seen>, plan: &Plan) {
        let Ok(mut memory) = self.memory.lock() else {
            return;
        };
        let now = Instant::now();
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
                .or_insert(now);
        }
        if memory.last.len() >= MAX_REMEMBERED || memory.alarm_matches.len() >= MAX_REMEMBERED {
            memory.last.clear();
            memory.alarm_matches.clear();
        }
        if plan.unconfirmed.is_empty() {
            memory.last.insert(environment_id, (now, seen));
        } else {
            // Asked again on the next judgment, to confirm the break.
            memory.last.remove(&environment_id);
            debug!(
                environment_id,
                addresses = ?plan.unconfirmed,
                "an address stopped being reachable; waiting for the next check to confirm it"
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
                "SELECT DISTINCT ON (address) address, from_state, state \
                 FROM reachability_transitions \
                 WHERE environment_id = $1 \
                 ORDER BY address, at DESC, id DESC",
                [environment_id.into()],
            ))
            .await?;
        let mut recorded = BTreeMap::new();
        for row in rows {
            let address: String = row.try_get("", "address")?;
            let from: Option<String> = row.try_get("", "from_state")?;
            let state: String = row.try_get("", "state")?;
            recorded.insert(
                address,
                Recorded {
                    from: from.map(|state| state == REACHABLE),
                    reachable: state == REACHABLE,
                },
            );
        }

        let plan = plan(&recorded, seen, confirmed);
        for change in &plan.changes {
            txn.execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "INSERT INTO reachability_transitions \
                 (environment_id, address, way_in, from_state, state, reason, at) \
                 VALUES ($1, $2, $3, $4, $5, $6, now())",
                [
                    environment_id.into(),
                    change.address.clone().into(),
                    change.way_in.clone().into(),
                    change.from.map(state_name).into(),
                    state_name(change.reachable).into(),
                    change.reason.clone().into(),
                ],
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
mod tests {
    use super::*;
    use crate::reachability::model::{AddressSource, Audience};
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

    fn scope() -> TransitionScope {
        TransitionScope {
            project_id: 3,
            project_slug: "shop".to_string(),
            environment_id: 7,
            environment_name: "production".to_string(),
            deployment_id: Some(11),
            deployed: true,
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

        let all = summarize(&[reachable("a.example.com"), reachable("b.example.com")])
            .expect("a summary");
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
        let summary = summarize(&[
            address("a.example.com", ReachState::Unknown, false),
            broken("b.example.com"),
        ])
        .expect("a summary");
        assert_eq!(summary.state, ReachSummaryState::NotReachable);
        assert_eq!(
            summary.reason.as_deref(),
            Some("b.example.com is NotReachable")
        );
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

        fn take(counter: &AtomicUsize) -> bool {
            counter
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(1)
                })
                .is_ok()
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

        async fn close(&self, scope: &TransitionScope) -> Result<(), TransitionError> {
            if Self::take(&self.failures) {
                return Err(self.failure(scope));
            }
            if self.open.swap(false, Ordering::SeqCst) {
                self.resolved.fetch_add(1, Ordering::SeqCst);
            }
            Ok(())
        }
    }

    fn latest_row(from: Option<&str>, state: &str) -> Vec<BTreeMap<&'static str, Value>> {
        vec![BTreeMap::from([
            ("address", Value::from("a.example.com")),
            ("from_state", Value::from(from.map(str::to_string))),
            ("state", Value::from(state)),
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
        let transitions = ReachabilityTransitions::new(db.clone(), alarms.clone())
            .with_confirm_after(Duration::ZERO);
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
        let transitions = ReachabilityTransitions::new(db.clone(), alarms.clone())
            .with_confirm_after(Duration::ZERO);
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
        let transitions = ReachabilityTransitions::new(db.clone(), alarms.clone())
            .with_confirm_after(Duration::ZERO);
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
        let transitions = ReachabilityTransitions::new(db.clone(), alarms.clone())
            .with_confirm_after(Duration::ZERO);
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

    /// An environment whose addresses never change is still read once a day,
    /// which is when history beyond the retention is removed.
    #[tokio::test]
    async fn a_remembered_answer_is_checked_against_the_database_again_after_a_day() {
        let recorded = || latest_row(None, REACHABLE);
        let up = [reachable("a.example.com")];

        let db = database(vec![recorded(), recorded()]);
        let remembered =
            ReachabilityTransitions::new(db.clone(), Arc::new(StoredAlarms::default()));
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
        let transitions =
            ReachabilityTransitions::new(db.clone(), Arc::new(StoredAlarms::default()))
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
        let transitions =
            ReachabilityTransitions::new(db.clone(), Arc::new(StoredAlarms::default()));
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
        let transitions =
            ReachabilityTransitions::new(db.clone(), Arc::new(StoredAlarms::default()));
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

    /// A project and an environment in a real database, and the scope a
    /// judgment of that environment carries.
    async fn stored_scope(db: &Arc<DatabaseConnection>) -> TransitionScope {
        use sea_orm::{ActiveModelTrait, Set};
        use temps_entities::{environments, projects};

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
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("production".into()),
            slug: Set("production".into()),
            subdomain: Set("shop-production".into()),
            host: Set(String::new()),
            upstreams: Set(Default::default()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("environment");
        TransitionScope {
            project_id: project.id,
            project_slug: "shop".into(),
            environment_id: environment.id,
            environment_name: "production".into(),
            deployment_id: None,
            deployed: true,
        }
    }

    /// History beyond the retention goes, for every environment at once; the
    /// newest row of an address stays however old it is, because it is the
    /// address's current state.
    #[tokio::test]
    async fn history_beyond_the_retention_is_removed_and_the_current_state_kept() {
        let Ok(test_db) = temps_test_utils::TestDatabase::with_migrations().await else {
            eprintln!("Docker/Postgres unavailable; skipping");
            return;
        };
        let db = test_db.connection_arc();
        let scope = stored_scope(&db).await;
        let stored = |address: &'static str,
                      from: Option<&'static str>,
                      state: &'static str,
                      days_ago: i32| {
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
        async fn is_configured(
            &self,
        ) -> Result<bool, temps_core::notifications::NotificationError> {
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
        let Ok(test_db) = temps_test_utils::TestDatabase::with_migrations().await else {
            eprintln!("Docker/Postgres unavailable; skipping");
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

        alarms.close(&scope).await.expect("closed");
        assert_eq!(stored().await, ["resolved"]);

        // A second outage minutes later is inside the cooldown: no alarm, and
        // the caller is told so instead of believing one was raised.
        assert!(!alarms
            .open(&scope, "shop.example.com", reason, false)
            .await
            .expect("held back"));
        assert_eq!(stored().await, ["resolved"]);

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
        let Ok(test_db) = temps_test_utils::TestDatabase::with_migrations().await else {
            eprintln!("Docker/Postgres unavailable; skipping");
            return;
        };
        let db = test_db.connection_arc();
        let scope = stored_scope(&db).await;
        let environment_id = scope.environment_id;
        let alarms = Arc::new(StoredAlarms::default());
        let transitions = ReachabilityTransitions::new(db.clone(), alarms.clone())
            .with_confirm_after(Duration::ZERO);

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

        // The domain is removed from the environment: its rows go, and the
        // episode closes.
        restarted
            .record(&scope, &[never_set_up("shop-production.localho.st")])
            .await
            .expect("forgotten");
        assert!(rows(db.clone(), environment_id).await.is_empty());
        assert_eq!(alarms.resolved(), 1);
    }
}
