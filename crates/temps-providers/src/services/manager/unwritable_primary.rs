// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! F-ha-20: fail over from a primary that takes no writes while its keeper
//! keeps reporting.
//!
//! pg_auto_failover fails over when the primary's keeper stops reporting,
//! or reports PostgreSQL not running. A full disk can leave neither: the
//! PostgreSQL that crashed sticks in recovery and refuses connections, the
//! monitor's health check of it fails, yet its postmaster runs and its
//! keeper keeps reporting `primary`. Writes then stay down until someone
//! frees space by hand.
//!
//! The health monitor checks such a cluster on every tick. Once its
//! primary has taken no writes for [`UNWRITABLE_PRIMARY_FAILOVER_AFTER`]
//! and an in-sync standby can take over, Temps asks the monitor for the
//! failover the console's Promote asks for: it calls the monitor's
//! `pgautofailover.perform_promotion`, the function `pg_autoctl perform
//! promotion` calls, and returns once the monitor accepted it. (The
//! command itself waits for the standby to reach `primary`, which it does
//! only once the old primary rejoins as its standby: with that primary
//! stuck, it never returns, whatever `--wait` says.) Nothing is promoted by
//! hand: the monitor runs the failover, demoting the old primary before the
//! standby takes writes, so two primaries never take writes at once. It asks once per
//! [`UNWRITABLE_PRIMARY_RETRY_AFTER`] at most, and never while the
//! monitor reports a transition, an ambiguous primary, or no standby that
//! is in sync.

use crate::services::cluster_state::{
    is_role_data_member, is_role_monitor, keeper_reports, reports_writer_state, unwritable_primary,
};
use crate::services::*;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QuerySelect, TransactionTrait};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use temps_entities::{external_services, service_members};
use tracing::{info, warn};

/// How long a cluster's primary takes no writes, from the first check that
/// found it, before Temps asks the monitor to fail over. Long enough for a
/// PostgreSQL that restarts on its own to come back; far shorter than an
/// outage waiting for someone to free disk space.
pub const UNWRITABLE_PRIMARY_FAILOVER_AFTER: Duration = Duration::from_secs(60);

/// The shortest time between two failover requests for one episode: a
/// request that failed or did not move the primary is made again after it.
pub const UNWRITABLE_PRIMARY_RETRY_AFTER: Duration = Duration::from_secs(5 * 60);

/// How long one failover request may take: connecting to the monitor and
/// its acceptance. The monitor then stands the old primary down and the
/// standby takes writes on its own.
pub const UNWRITABLE_PRIMARY_FAILOVER_TIMEOUT: Duration = Duration::from_secs(30);

/// The longest one step with the monitor may take: connecting, or one
/// statement (the monitor also cancels a statement past it, so an
/// abandoned promotion request rolls back there rather than landing late).
pub const MONITOR_STEP_TIMEOUT: Duration = Duration::from_secs(5);

/// The longest Temps holds a cluster's row lock for a failover request:
/// the monitor read again and the request, one [`MONITOR_STEP_TIMEOUT`]
/// each. Connecting to the monitor happens before the lock is taken.
pub const FAILOVER_LOCK_HELD_AT_MOST: Duration = Duration::from_secs(10);

/// The longest a failover request waits for a cluster's row lock, held by
/// a lifecycle action, before giving up until the next attempt.
const FAILOVER_LOCK_WAIT: Duration = Duration::from_secs(5);

/// How many failover requests run at once across all clusters, each
/// holding one control-plane database connection, so clusters stalling
/// together cannot drain the pool.
pub const MAX_CONCURRENT_FAILOVER_REQUESTS: usize = 2;

/// The pg_auto_failover formation Temps registers every cluster in.
const FORMATION: &str = "default";

/// Ask the monitor `client` is connected to to fail over to `nodename`:
/// what `pg_autoctl perform promotion` asks, without waiting for the
/// promotion to finish. The monitor refuses a member that is not a stable
/// standby, or a group in the middle of a transition. `Ok(false)` when it
/// had nothing to do (the member is already the primary).
pub(crate) async fn request_promotion(
    client: &tokio_postgres::Client,
    nodename: &str,
) -> Result<bool, tokio_postgres::Error> {
    let row = client
        .query_one(
            "SELECT pgautofailover.perform_promotion($1::text, $2::text)",
            &[&FORMATION, &nodename],
        )
        .await?;
    row.try_get(0)
}

/// What one monitor report says about a cluster's primary taking writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnwritablePrimaryVerdict {
    /// A member serves writes, or the monitor could not be read: there is
    /// nothing to decide.
    Writable,
    /// `primary` takes no writes, but asking for a failover now is not
    /// safe, or not Temps' to do; `reason` says why.
    Hold { primary: String, reason: String },
    /// `primary` takes no writes while its keeper keeps reporting, and
    /// `standby` is in sync and can take over.
    FailOver { primary: String, standby: String },
}

impl UnwritablePrimaryVerdict {
    /// The primary that takes no writes, if any.
    pub fn primary(&self) -> Option<&str> {
        match self {
            Self::Writable => None,
            Self::Hold { primary, .. } | Self::FailOver { primary, .. } => Some(primary),
        }
    }
}

/// Decide from one monitor report whether to ask for a failover away from
/// a primary that takes no writes. Fails closed: anything the report does
/// not show plainly is a [`UnwritablePrimaryVerdict::Hold`]. Only a
/// standby Temps may promote is chosen, by the same rule as the automatic
/// request ([`RecordedDataMember::allows_promotion`] on the report's
/// `data_members`), so the console never names one Temps would refuse; a
/// report not built from Temps' records falls back to its `down_members`.
/// [`unwritable_primary_verdict_among`] takes the rule explicitly.
pub fn unwritable_primary_verdict(report: &ClusterHealthReport) -> UnwritablePrimaryVerdict {
    unwritable_primary_verdict_among(report, &|nodename: &str| {
        if !report.data_members.is_empty() {
            return report
                .data_members
                .iter()
                .find(|m| m.is_listed_as(nodename))
                .ok_or_else(|| format!("standby {nodename} is not a data member Temps knows"))?
                .allows_promotion();
        }
        match report
            .down_members
            .iter()
            .find(|d| d.is_listed_as(nodename))
        {
            Some(down) => Err(format!(
                "Temps records standby member {} as not running",
                down.container_name
            )),
            None => Ok(()),
        }
    })
}

/// [`unwritable_primary_verdict`], promoting only a standby `promotable`
/// accepts (by its monitor name), the next eligible one otherwise.
///
/// The standby promoted is one at the most advanced WAL position any
/// quorum standby reported, never one behind another: with several quorum
/// standbys (`ANY n`) a commit can be acknowledged by one of them alone,
/// after the primary's last report, so reaching the primary's reported
/// position does not show a standby has every acknowledged commit. Once
/// the primary has taken no writes for [`UNWRITABLE_PRIMARY_FAILOVER_AFTER`]
/// and the standbys' keepers reported within the last 30s, their reported
/// positions are their final ones. Priority only breaks a tie.
pub(crate) fn unwritable_primary_verdict_among(
    report: &ClusterHealthReport,
    promotable: &dyn Fn(&str) -> Result<(), String>,
) -> UnwritablePrimaryVerdict {
    let Some(primary) = unwritable_primary(report) else {
        return UnwritablePrimaryVerdict::Writable;
    };
    let hold = |reason: String| UnwritablePrimaryVerdict::Hold {
        primary: primary.nodename.clone(),
        reason,
    };
    // A silent keeper is pg_auto_failover's own case: the monitor fails
    // over once it gives up on the node.
    if !keeper_reports(primary) {
        return hold(format!(
            "its keeper has not reported for {}s, so the monitor fails over on its own",
            primary.seconds_since_report
        ));
    }
    let writers: Vec<&str> = report
        .members
        .iter()
        .filter(|m| reports_writer_state(&m.reported_state))
        .map(|m| m.nodename.as_str())
        .collect();
    if writers.len() > 1 {
        return hold(format!(
            "more than one member reports a writable state ({})",
            writers.join(", ")
        ));
    }
    if let Some(moving) = report
        .members
        .iter()
        .find(|m| m.goal_state != m.reported_state)
    {
        return hold(format!(
            "the monitor is already moving {} from {} to {}",
            moving.nodename, moving.reported_state, moving.goal_state
        ));
    }
    // F-ha-21: only a primary that last reported `primary` waited for its
    // synchronous standby before acknowledging a commit. One in
    // `wait_primary` (or `single`) acknowledged writes the standby may not
    // have, which a failover would lose.
    if primary.reported_state != "primary" {
        return hold(format!(
            "it last reported {}, not primary: it may have acknowledged writes without a \
             synchronous standby, which a failover would lose",
            primary.reported_state
        ));
    }
    let Some(primary_lsn) = primary.reported_lsn else {
        return hold(
            "the monitor gives no WAL position for it, so a standby cannot be shown to have \
             every write it acknowledged"
                .to_string(),
        );
    };
    let candidates: Vec<&ClusterMemberHealth> = report
        .members
        .iter()
        .filter(|m| {
            m.nodename != primary.nodename
                && m.reported_state == "secondary"
                && m.goal_state == "secondary"
                && m.health == 1
                && keeper_reports(m)
                && m.candidate_priority > 0
                && m.replication_quorum
        })
        .collect();
    if candidates.is_empty() {
        return hold(
            "no standby is a healthy, promotable secondary in the replication quorum, so a \
             failover could lose committed writes"
                .to_string(),
        );
    }
    // Every standby that can acknowledge a commit (one in the replication
    // quorum, whatever its health) must have reported a position: one
    // without could hold a commit no other standby has, so no standby can
    // be shown to be the most advanced.
    let quorum_standbys = || {
        report
            .members
            .iter()
            .filter(|m| m.nodename != primary.nodename && m.replication_quorum)
    };
    let unknown: Vec<&str> = quorum_standbys()
        .filter(|m| m.reported_lsn.is_none())
        .map(|m| m.nodename.as_str())
        .collect();
    if !unknown.is_empty() {
        return hold(format!(
            "the monitor gives no WAL position for quorum standby {}, which may hold a commit \
             no other standby has, so the most advanced standby cannot be shown",
            unknown.join(", ")
        ));
    }
    // The most advanced position any quorum standby reported, and at
    // least the primary's own.
    let most_advanced = quorum_standbys()
        .filter_map(|m| m.reported_lsn)
        .fold(primary_lsn, i64::max);
    let caught_up: Vec<&&ClusterMemberHealth> = candidates
        .iter()
        .filter(|m| m.reported_lsn.is_some_and(|lsn| lsn >= most_advanced))
        .collect();
    let mut refused = Vec::new();
    let standby = caught_up
        .iter()
        .filter(|m| match promotable(&m.nodename) {
            Ok(()) => true,
            Err(reason) => {
                refused.push(reason);
                false
            }
        })
        .max_by(|a, b| {
            a.candidate_priority
                .cmp(&b.candidate_priority)
                .then_with(|| b.nodename.cmp(&a.nodename))
        });
    match standby {
        Some(standby) => UnwritablePrimaryVerdict::FailOver {
            primary: primary.nodename.clone(),
            standby: standby.nodename.clone(),
        },
        None if !caught_up.is_empty() => hold(format!(
            "no standby at the most advanced WAL position {} can be promoted: {}",
            lsn_text(most_advanced),
            refused.join("; ")
        )),
        None if most_advanced > primary_lsn => hold(format!(
            "a quorum standby reported WAL position {}, past the primary's last reported {}, \
             and no healthy promotable standby has reached it ({}), so a failover could lose \
             a commit only that standby acknowledged",
            lsn_text(most_advanced),
            lsn_text(primary_lsn),
            candidates
                .iter()
                .map(|m| format!(
                    "{} at {}",
                    m.nodename,
                    m.reported_lsn
                        .map_or_else(|| "unknown".to_string(), lsn_text)
                ))
                .collect::<Vec<_>>()
                .join(", ")
        )),
        None => hold(format!(
            "no standby has reached the primary's last reported WAL position {} ({}), so a \
             failover could lose committed writes",
            lsn_text(primary_lsn),
            candidates
                .iter()
                .map(|m| format!(
                    "{} at {}",
                    m.nodename,
                    m.reported_lsn
                        .map_or_else(|| "unknown".to_string(), lsn_text)
                ))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// A WAL byte position as PostgreSQL writes an LSN (`3/0A000060`).
fn lsn_text(lsn: i64) -> String {
    format!("{:X}/{:08X}", lsn >> 32, lsn & 0xFFFF_FFFF)
}

/// Every member's reported and goal state, in a stable order: what must
/// not change between deciding on a failover and asking for it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FormationState(Vec<(String, String, String)>);

impl FormationState {
    pub fn of(report: &ClusterHealthReport) -> Self {
        let mut states: Vec<(String, String, String)> = report
            .members
            .iter()
            .map(|m| {
                (
                    m.nodename.clone(),
                    m.reported_state.clone(),
                    m.goal_state.clone(),
                )
            })
            .collect();
        states.sort();
        Self(states)
    }
}

impl std::fmt::Display for FormationState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let states: Vec<String> = self
            .0
            .iter()
            .map(|(name, reported, goal)| format!("{name}={reported}→{goal}"))
            .collect();
        f.write_str(&states.join(", "))
    }
}

/// Whether the failover decided on (`decided`, over `formation`) still
/// holds on `now`, the monitor read right before asking for it. `Err` says
/// what changed: the request is then not made.
pub fn decision_still_holds(
    decided: &UnwritablePrimaryVerdict,
    formation: &FormationState,
    now: &ClusterHealthReport,
    promotable: &dyn Fn(&str) -> Result<(), String>,
) -> Result<(), String> {
    let current = FormationState::of(now);
    if &current != formation {
        return Err(format!(
            "the formation changed since the decision (was {formation}, now {current})"
        ));
    }
    let verdict = unwritable_primary_verdict_among(now, promotable);
    if &verdict != decided {
        return Err(format!(
            "the verdict changed since the decision (was {decided:?}, now {verdict:?})"
        ));
    }
    Ok(())
}

/// One stretch of a cluster's primary taking no writes.
#[derive(Debug, Clone)]
struct Episode {
    /// Tells this episode from a later one of the same cluster, so a
    /// request queued in one is not made in the next.
    generation: u64,
    primary: String,
    formation: FormationState,
    since: Instant,
    /// A request asked in this episode is on its way and has not finished:
    /// no second one is asked meanwhile. Cleared however it ends
    /// ([`RequestReservation`]).
    reserved: bool,
    /// When a promotion was last sent to the monitor in this episode: the
    /// retry cooldown counts from here, and only a sent request sets it.
    asked_at: Option<Instant>,
}

/// What [`UnwritablePrimaryEpisodes`] keeps under its lock.
#[derive(Debug, Default)]
struct Tracked {
    episodes: HashMap<i32, Episode>,
    /// When a check last found each cluster's primary writing, or the
    /// cluster not running: an outage a check saw before then is over, and
    /// never starts an episode.
    ended_at: HashMap<i32, Instant>,
}

impl Tracked {
    /// Whether a check that read `service_id`'s cluster at `now` is older
    /// news than what is already recorded: a recovery seen since, or the
    /// start of the current episode. It then neither starts nor decides
    /// anything (a check that stalled while a later one went on).
    fn is_stale(&self, service_id: i32, now: Instant) -> bool {
        self.ended_at.get(&service_id).is_some_and(|at| now < *at)
            || self
                .episodes
                .get(&service_id)
                .is_some_and(|episode| now < episode.since)
    }

    /// End `service_id`'s episode, if any, as of a check at `now`.
    fn end_at(&mut self, service_id: i32, now: Instant) {
        self.episodes.remove(&service_id);
        let at = self.ended_at.entry(service_id).or_insert(now);
        *at = (*at).max(now);
    }
}

/// The clusters whose primary takes no writes, since when, and when Temps
/// last asked the monitor to fail over, keyed by service id, with when each
/// was last found writing. Shared by the services checked concurrently in
/// a health cycle. Bounded by the number of clusters: entries of clusters
/// no longer checked are dropped. The lock is never held across an
/// `await`.
#[derive(Debug)]
pub struct UnwritablePrimaryEpisodes {
    tracked: Mutex<Tracked>,
    /// Bounds the failover requests in flight to
    /// [`MAX_CONCURRENT_FAILOVER_REQUESTS`].
    requests: tokio::sync::Semaphore,
    /// The generation the next episode gets.
    next_generation: std::sync::atomic::AtomicU64,
}

impl Default for UnwritablePrimaryEpisodes {
    fn default() -> Self {
        Self {
            tracked: Mutex::default(),
            requests: tokio::sync::Semaphore::new(MAX_CONCURRENT_FAILOVER_REQUESTS),
            next_generation: std::sync::atomic::AtomicU64::new(0),
        }
    }
}

impl UnwritablePrimaryEpisodes {
    fn lock(&self) -> std::sync::MutexGuard<'_, Tracked> {
        self.tracked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Record a check of `service_id`'s cluster at `now`, whose members
    /// were in `formation`, and say whether to ask for a failover now: only
    /// for a [`UnwritablePrimaryVerdict::FailOver`] whose primary has taken
    /// no writes, with no member changing state, for
    /// [`UNWRITABLE_PRIMARY_FAILOVER_AFTER`], and at most once per
    /// [`UNWRITABLE_PRIMARY_RETRY_AFTER`] after the last promotion sent. A
    /// `true` counts as a promotion sent at `now`.
    pub fn should_ask(
        &self,
        service_id: i32,
        verdict: &UnwritablePrimaryVerdict,
        formation: &FormationState,
        now: Instant,
    ) -> bool {
        let Some(generation) = self.ask_in_episode(service_id, verdict, formation, now) else {
            return false;
        };
        self.dispatch(service_id, generation, now);
        self.release(service_id, generation);
        true
    }

    /// Record that `service_id`'s cluster was seen at `now` with `primary`
    /// taking no writes and its members in `formation`, without deciding
    /// anything: another primary or any member changing state starts a
    /// new episode, whose bound runs from `now`. A check older than the
    /// last recovery or the current episode changes nothing.
    pub fn observe(
        &self,
        service_id: i32,
        primary: &str,
        formation: &FormationState,
        now: Instant,
    ) {
        let mut tracked = self.lock();
        if tracked.is_stale(service_id, now) {
            return;
        }
        let fresh = || Episode {
            generation: self
                .next_generation
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            primary: primary.to_string(),
            formation: formation.clone(),
            since: now,
            reserved: false,
            asked_at: None,
        };
        let episode = tracked.episodes.entry(service_id).or_insert_with(fresh);
        if episode.primary != primary || &episode.formation != formation {
            *episode = fresh();
        }
    }

    /// Whether to ask for a failover now, as [`Self::should_ask`] decides,
    /// without recording a promotion as sent: the episode is reserved
    /// until [`Self::release`], and the cooldown starts only at
    /// [`Self::dispatch`]. Returns the generation of the episode asked in.
    pub fn ask_in_episode(
        &self,
        service_id: i32,
        verdict: &UnwritablePrimaryVerdict,
        formation: &FormationState,
        now: Instant,
    ) -> Option<u64> {
        let mut tracked = self.lock();
        if tracked.is_stale(service_id, now) {
            return None;
        }
        let Some(primary) = verdict.primary() else {
            tracked.end_at(service_id, now);
            return None;
        };
        let fresh = || Episode {
            generation: self
                .next_generation
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            primary: primary.to_string(),
            formation: formation.clone(),
            since: now,
            reserved: false,
            asked_at: None,
        };
        let episode = tracked.episodes.entry(service_id).or_insert_with(fresh);
        // Another primary, or any member changing state, starts over: the
        // bound is of one unchanged formation.
        if episode.primary != primary || &episode.formation != formation {
            *episode = fresh();
        }
        if !matches!(verdict, UnwritablePrimaryVerdict::FailOver { .. })
            || episode.reserved
            || now.saturating_duration_since(episode.since) < UNWRITABLE_PRIMARY_FAILOVER_AFTER
            || episode.asked_at.is_some_and(|at| {
                now.saturating_duration_since(at) < UNWRITABLE_PRIMARY_RETRY_AFTER
            })
        {
            return None;
        }
        episode.reserved = true;
        Some(episode.generation)
    }

    /// Record that the promotion asked in episode `generation` of
    /// `service_id` is being sent at `now`, if that episode is still the
    /// current one and past [`UNWRITABLE_PRIMARY_FAILOVER_AFTER`]: the
    /// retry cooldown starts here. `false` means it must not be sent.
    pub fn dispatch(&self, service_id: i32, generation: u64, now: Instant) -> bool {
        let mut tracked = self.lock();
        let Some(episode) = tracked.episodes.get_mut(&service_id) else {
            return false;
        };
        if episode.generation != generation
            || now.saturating_duration_since(episode.since) < UNWRITABLE_PRIMARY_FAILOVER_AFTER
        {
            return false;
        }
        episode.asked_at = Some(now);
        true
    }

    /// End episode `generation` of `service_id`: the primary was found
    /// taking writes again, so a later failure waits the full
    /// [`UNWRITABLE_PRIMARY_FAILOVER_AFTER`] anew, and a check that saw it
    /// unwritable before now starts nothing. A later episode is left alone.
    pub fn end(&self, service_id: i32, generation: u64) {
        let mut tracked = self.lock();
        if tracked
            .episodes
            .get(&service_id)
            .is_some_and(|episode| episode.generation == generation)
        {
            tracked.end_at(service_id, Instant::now());
        }
    }

    /// Wait for one of the [`MAX_CONCURRENT_FAILOVER_REQUESTS`] request
    /// slots, then return it only if the request asked in episode
    /// `generation` of `service_id` may still be made: that episode is
    /// still the current one (the cluster did not write again, nor change
    /// primary or formation, while the request waited) and, at `now()`
    /// read once the slot is free, still past
    /// [`UNWRITABLE_PRIMARY_FAILOVER_AFTER`]. `None` drops the request.
    pub async fn request_slot(
        &self,
        service_id: i32,
        generation: u64,
        now: impl FnOnce() -> Instant,
    ) -> Option<tokio::sync::SemaphorePermit<'_>> {
        let permit = self.requests.acquire().await.ok()?;
        let now = now();
        let due = self
            .lock()
            .episodes
            .get(&service_id)
            .is_some_and(|episode| {
                episode.generation == generation
                    && now.saturating_duration_since(episode.since)
                        >= UNWRITABLE_PRIMARY_FAILOVER_AFTER
            });
        due.then_some(permit)
    }

    /// The request asked in episode `generation` of `service_id` has
    /// finished, sent or not: the next check that qualifies may ask again,
    /// at once if nothing was sent ([`Self::dispatch`] never ran), else
    /// once the cooldown from that dispatch has passed. A later episode is
    /// left alone.
    pub fn release(&self, service_id: i32, generation: u64) {
        if let Some(episode) = self.lock().episodes.get_mut(&service_id) {
            if episode.generation == generation {
                episode.reserved = false;
            }
        }
    }

    /// How long `service_id`'s primary has taken no writes, as of `now`.
    pub fn unwritable_for(&self, service_id: i32, now: Instant) -> Option<Duration> {
        self.lock()
            .episodes
            .get(&service_id)
            .map(|episode| now.saturating_duration_since(episode.since))
    }

    /// End `service_id`'s episode: its check found it writing, or not a
    /// running cluster. A check that saw it unwritable before now, and
    /// finishes later, starts nothing.
    pub fn clear(&self, service_id: i32) {
        self.lock().end_at(service_id, Instant::now());
    }

    /// Keep only the clusters in `checked`.
    pub fn retain(&self, checked: &HashSet<i32>) {
        let mut tracked = self.lock();
        tracked.episodes.retain(|id, _| checked.contains(id));
        tracked.ended_at.retain(|id, _| checked.contains(id));
    }

    /// The clusters in an episode.
    pub fn len(&self) -> usize {
        self.lock().episodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lock().episodes.is_empty()
    }
}

/// The last check before a promotion is sent, on the monitor's nodes `now`
/// read again under the row lock: the decision still holds
/// ([`decision_still_holds`]) and its episode is still the current one and
/// due ([`UnwritablePrimaryEpisodes::dispatch`], which starts the retry
/// cooldown). A primary found taking writes again ends the episode, so a
/// relapse waits the full [`UNWRITABLE_PRIMARY_FAILOVER_AFTER`].
pub(crate) fn send_only_while_due(
    episodes: &UnwritablePrimaryEpisodes,
    service_id: i32,
    generation: u64,
    decided: &UnwritablePrimaryVerdict,
    formation: &FormationState,
    now: &ClusterHealthReport,
    promotable: &dyn Fn(&str) -> Result<(), String>,
) -> Result<(), String> {
    if unwritable_primary(now).is_none() {
        episodes.end(service_id, generation);
    }
    decision_still_holds(decided, formation, now, promotable)?;
    if !episodes.dispatch(service_id, generation, Instant::now()) {
        return Err(
            "its outage episode ended, or is not yet due, while the request waited".to_string(),
        );
    }
    Ok(())
}

/// The reservation of a request asked in one episode, released however
/// the request ends: sent, refused, dropped or abandoned on an early
/// return ([`UnwritablePrimaryEpisodes::release`]).
pub(crate) struct RequestReservation<'a> {
    episodes: &'a UnwritablePrimaryEpisodes,
    service_id: i32,
    generation: u64,
}

impl<'a> RequestReservation<'a> {
    pub(crate) fn new(
        episodes: &'a UnwritablePrimaryEpisodes,
        service_id: i32,
        generation: u64,
    ) -> Self {
        Self {
            episodes,
            service_id,
            generation,
        }
    }
}

impl Drop for RequestReservation<'_> {
    fn drop(&mut self) {
        self.episodes.release(self.service_id, self.generation);
    }
}

/// Why a failover Temps meant to ask for was not asked, or not accepted.
#[derive(Debug, thiserror::Error)]
pub enum UnwritablePrimaryFailoverError {
    #[error("cannot reach the monitor of cluster service {service_id}: {reason}")]
    MonitorUnreachable { service_id: i32, reason: String },
    /// Nothing was asked: the cluster no longer qualifies. Not a failure.
    #[error(
        "cluster service {service_id} no longer qualifies for a failover from {primary} to \
         {standby}: {reason}"
    )]
    NotEligible {
        service_id: i32,
        primary: String,
        standby: String,
        reason: String,
    },
    #[error(
        "the monitor of cluster service {service_id} rejected promoting {standby} away from \
         {primary}: {reason}"
    )]
    PromotionRejected {
        service_id: i32,
        primary: String,
        standby: String,
        reason: String,
    },
    #[error(
        "the monitor of cluster service {service_id} did not answer the request to promote \
         {standby} within {timeout_secs}s"
    )]
    TimedOut {
        service_id: i32,
        standby: String,
        timeout_secs: u64,
    },
    #[error(
        "the failover request for cluster service {service_id} held its row lock for {limit_secs}s \
         without the monitor answering; the lock was released and nothing was asked"
    )]
    LockHeldTooLong { service_id: i32, limit_secs: u64 },
    #[error("database error while failing over cluster service {service_id}: {source}")]
    Database {
        service_id: i32,
        #[source]
        source: sea_orm::DbErr,
    },
}

/// A failover Temps asked the monitor for, and how the request went.
#[derive(Debug)]
pub struct UnwritablePrimaryFailover {
    pub primary: String,
    pub standby: String,
    pub member_id: i32,
    /// How long the primary had taken no writes when Temps asked.
    pub unwritable_for: Duration,
    /// Why the request failed; the next one is made after
    /// [`UNWRITABLE_PRIMARY_RETRY_AFTER`].
    pub outcome: Result<(), UnwritablePrimaryFailoverError>,
}

/// Audit record of a failover Temps asked for on its own. The actor is the
/// server's cluster health monitor, not a user.
#[derive(Debug, Clone, Serialize)]
pub struct UnwritablePrimaryFailoverAudit {
    pub service_id: i32,
    pub service_name: String,
    pub primary: String,
    pub standby: String,
    pub member_id: i32,
    pub unwritable_for_secs: u64,
    /// `requested` once the monitor accepted it, `failed` otherwise.
    pub outcome: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl UnwritablePrimaryFailoverAudit {
    pub fn new(service: &external_services::Model, failover: &UnwritablePrimaryFailover) -> Self {
        Self {
            service_id: service.id,
            service_name: service.name.clone(),
            primary: failover.primary.clone(),
            standby: failover.standby.clone(),
            member_id: failover.member_id,
            unwritable_for_secs: failover.unwritable_for.as_secs(),
            outcome: if failover.outcome.is_ok() {
                "requested"
            } else {
                "failed"
            },
            error: failover.outcome.as_ref().err().map(ToString::to_string),
        }
    }
}

impl temps_core::AuditOperation for UnwritablePrimaryFailoverAudit {
    fn operation_type(&self) -> String {
        "EXTERNAL_SERVICE_CLUSTER_UNWRITABLE_PRIMARY_FAILOVER".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        None
    }

    fn ip_address(&self) -> Option<String> {
        None
    }

    fn user_agent(&self) -> &str {
        "temps-server (cluster health monitor)"
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

/// The data member the monitor lists as `nodename`: under its container
/// name, or `node-<ordinal>` for clusters created before members were named
/// after their container.
fn data_member_listed_as<'a>(
    members: &'a [service_members::Model],
    nodename: &str,
) -> Option<&'a service_members::Model> {
    let data = || members.iter().filter(|m| is_role_data_member(&m.role));
    data()
        .find(|m| m.container_name == nodename)
        .or_else(|| data().find(|m| format!("node-{}", m.ordinal) == nodename))
}

/// Whether data member `member` may be promoted by Temps on its own: it
/// is recorded `running`. A member being removed (`removing`), failed,
/// stopped or in any other lifecycle state is not, even while the monitor
/// still reports it a healthy standby: its teardown may be under way.
pub(crate) fn standby_member_allows_promotion(
    member: &service_members::Model,
) -> Result<(), String> {
    if member.status != "running" {
        return Err(format!(
            "standby member {} (id {}) is '{}', not running",
            member.container_name, member.id, member.status
        ));
    }
    Ok(())
}

/// Temps' rule for which standby it may promote, by monitor name: one of
/// `members`, a data member ([`data_member_listed_as`]) recorded running
/// ([`standby_member_allows_promotion`]).
pub(crate) fn temps_allows_promoting(
    members: &[service_members::Model],
) -> impl Fn(&str) -> Result<(), String> + '_ {
    move |nodename: &str| {
        let member = data_member_listed_as(members, nodename)
            .ok_or_else(|| format!("standby {nodename} is not a data member Temps knows"))?;
        standby_member_allows_promotion(member)
    }
}

/// Whether cluster `service`, as read under its row lock, may still be
/// failed over: it is a running Postgres cluster. Any other status is a
/// lifecycle action (Stop, Start, Retry, a member restart, an upgrade) or
/// its end, which Temps does not race.
pub(crate) fn lifecycle_allows_failover(service: &external_services::Model) -> Result<(), String> {
    if service.topology != "cluster" || service.service_type != "postgres" {
        return Err(format!(
            "it is a {} {}, not a Postgres cluster",
            service.topology, service.service_type
        ));
    }
    if service.status != "running" {
        return Err(format!(
            "its status is now '{}', not running",
            service.status
        ));
    }
    Ok(())
}

impl ExternalServiceManager {
    /// Run `step` while holding cluster `service_id`'s row lock, the one
    /// every lifecycle action takes before changing its status, and only
    /// while it is still a running Postgres cluster
    /// ([`lifecycle_allows_failover`], else [`UnwritablePrimaryFailoverError::NotEligible`]
    /// via `not_eligible`) and, with a `standby_member_id`, that member is
    /// still one Temps may promote ([`standby_member_allows_promotion`]).
    /// `step` is then given the cluster's member rows read under the lock
    /// (none without a `standby_member_id`). A Stop or a removal that
    /// begins meanwhile waits for the lock.
    ///
    /// Every read here goes through the lock's own transaction, and `step`
    /// must not use the pool either: on a pool of one connection
    /// (`TEMPS_DB_MAX_CONNECTIONS=1`) it would wait for the connection the
    /// lock holds.
    ///
    /// Bounded so a stalled monitor cannot tie up a control-plane
    /// connection: the lock is waited for at most [`FAILOVER_LOCK_WAIT`]
    /// and held at most [`FAILOVER_LOCK_HELD_AT_MOST`]; past that `step` is
    /// abandoned and the transaction rolled back, releasing the lock.
    pub(crate) async fn with_running_cluster_held<T, Fut>(
        &self,
        service_id: i32,
        standby_member_id: Option<i32>,
        not_eligible: impl Fn(String) -> UnwritablePrimaryFailoverError,
        step: impl FnOnce(Vec<service_members::Model>) -> Fut,
    ) -> Result<T, UnwritablePrimaryFailoverError>
    where
        Fut: std::future::Future<Output = Result<T, UnwritablePrimaryFailoverError>>,
    {
        let database = |source: sea_orm::DbErr| UnwritablePrimaryFailoverError::Database {
            service_id,
            source,
        };
        let lock = self.db.begin().await.map_err(database)?;
        let held: Result<T, UnwritablePrimaryFailoverError> = async {
            sea_orm::ConnectionTrait::execute_unprepared(
                &lock,
                &format!(
                    "SET LOCAL lock_timeout = '{}ms'",
                    FAILOVER_LOCK_WAIT.as_millis()
                ),
            )
            .await
            .map_err(database)?;
            let Some(service) = external_services::Entity::find_by_id(service_id)
                .lock_exclusive()
                .one(&lock)
                .await
                .map_err(database)?
            else {
                return Err(not_eligible("the service was deleted".to_string()));
            };
            lifecycle_allows_failover(&service).map_err(&not_eligible)?;
            // A removal marks its member under this same lock and commits
            // before tearing it down, so what is read here is final: the
            // standby, and every other member `step` ranks it against.
            let mut members = Vec::new();
            if let Some(member_id) = standby_member_id {
                members = service_members::Entity::find()
                    .filter(service_members::Column::ServiceId.eq(service_id))
                    .all(&lock)
                    .await
                    .map_err(database)?;
                let member = members.iter().find(|m| m.id == member_id).ok_or_else(|| {
                    not_eligible(format!("standby member {member_id} was removed"))
                })?;
                standby_member_allows_promotion(member).map_err(&not_eligible)?;
            }
            tokio::time::timeout(FAILOVER_LOCK_HELD_AT_MOST, step(members))
                .await
                .map_err(|_| UnwritablePrimaryFailoverError::LockHeldTooLong {
                    service_id,
                    limit_secs: FAILOVER_LOCK_HELD_AT_MOST.as_secs(),
                })?
        }
        .await;
        match held {
            Ok(value) => {
                // The lock's transaction wrote nothing: a commit that fails
                // loses nothing, and what `step` did (a promotion the
                // monitor accepted) stands. Reporting it failed would be
                // false.
                if let Err(error) = lock.commit().await {
                    warn!(
                        service_id,
                        error = %error,
                        "Could not commit the failover request's row lock after its step \
                         succeeded; the connection drops the lock"
                    );
                }
                Ok(value)
            }
            Err(error) => {
                if let Err(rollback) = lock.rollback().await {
                    warn!(
                        service_id,
                        error = %rollback,
                        "Could not roll back the failover request's row lock; the connection \
                         drops it"
                    );
                }
                Err(error)
            }
        }
    }

    /// Check running Postgres cluster `service` for a primary that takes no
    /// writes (F-ha-20) and, once `episodes` says it is time, ask the
    /// monitor to fail over to the in-sync standby. Returns the request
    /// made, if one was; the caller audits it.
    pub async fn fail_over_unwritable_primary(
        &self,
        service: &external_services::Model,
        episodes: &UnwritablePrimaryEpisodes,
    ) -> Option<UnwritablePrimaryFailover> {
        if lifecycle_allows_failover(service).is_err() {
            episodes.clear(service.id);
            return None;
        }
        let report = self.cluster_health(service).await;
        let Some(unwritable) = unwritable_primary(&report) else {
            episodes.clear(service.id);
            return None;
        };
        // Recorded before anything that can fail: a primary or formation
        // change seen now restarts the bound even if this check stops here.
        let now = Instant::now();
        episodes.observe(
            service.id,
            &unwritable.nodename,
            &FormationState::of(&report),
            now,
        );
        // Which standbys Temps may promote decides which one is chosen, so
        // the members are read before the verdict.
        let members = match service_members::Entity::find()
            .filter(service_members::Column::ServiceId.eq(service.id))
            .all(self.db.as_ref())
            .await
        {
            Ok(members) => members,
            Err(error) => {
                warn!(
                    service_id = service.id,
                    error = %error,
                    "Could not load the cluster's members to check it for an unwritable \
                     primary; checking again later"
                );
                return None;
            }
        };
        let promotable = temps_allows_promoting(&members);
        let verdict = unwritable_primary_verdict_among(&report, &promotable);
        let formation = FormationState::of(&report);
        let Some(generation) = episodes.ask_in_episode(service.id, &verdict, &formation, now)
        else {
            if let UnwritablePrimaryVerdict::Hold { primary, reason } = &verdict {
                warn!(
                    service_id = service.id,
                    primary = %primary,
                    reason = %reason,
                    "Cluster primary takes no writes; Temps is not asking for a failover"
                );
            }
            return None;
        };
        // Released however this request ends, sent or not.
        let _reservation = RequestReservation::new(episodes, service.id, generation);
        let decided = verdict.clone();
        let UnwritablePrimaryVerdict::FailOver { primary, standby } = verdict else {
            return None;
        };
        let unwritable_for = episodes
            .unwritable_for(service.id, now)
            .unwrap_or(UNWRITABLE_PRIMARY_FAILOVER_AFTER);
        // The verdict chose it among the members `promotable` accepts.
        let member = data_member_listed_as(&members, &standby)?;
        warn!(
            service_id = service.id,
            primary = %primary,
            standby = %standby,
            member_id = member.id,
            unwritable_secs = unwritable_for.as_secs(),
            "Cluster primary has taken no writes while its keeper keeps reporting; asking the \
             monitor to fail over to the in-sync standby"
        );
        // At most MAX_CONCURRENT_FAILOVER_REQUESTS at once; the others wait
        // here, holding no connection, and are dropped if their episode
        // ended while they waited.
        let Some(_permit) = episodes
            .request_slot(service.id, generation, Instant::now)
            .await
        else {
            info!(
                service_id = service.id,
                primary = %primary,
                standby = %standby,
                "Dropping the queued failover request: the cluster wrote again or changed \
                 while it waited"
            );
            return None;
        };
        let outcome = match tokio::time::timeout(
            UNWRITABLE_PRIMARY_FAILOVER_TIMEOUT,
            self.request_promotion_from_monitor(
                service.id,
                &members,
                member.id,
                &decided,
                &formation,
                (episodes, generation),
            ),
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(_) => Err(UnwritablePrimaryFailoverError::TimedOut {
                service_id: service.id,
                standby: standby.clone(),
                timeout_secs: UNWRITABLE_PRIMARY_FAILOVER_TIMEOUT.as_secs(),
            }),
        };
        match &outcome {
            Ok(()) => info!(
                service_id = service.id,
                primary = %primary,
                standby = %standby,
                "The monitor accepted the failover away from the unwritable primary"
            ),
            Err(error @ UnwritablePrimaryFailoverError::NotEligible { .. }) => {
                info!(
                    service_id = service.id,
                    primary = %primary,
                    standby = %standby,
                    reason = %error,
                    "Not asking for the failover away from the unwritable primary: the cluster \
                     changed right before"
                );
                return None;
            }
            Err(error) => warn!(
                service_id = service.id,
                primary = %primary,
                standby = %standby,
                error = %error,
                retry_secs = UNWRITABLE_PRIMARY_RETRY_AFTER.as_secs(),
                "Failover away from the unwritable primary failed; asking again later"
            ),
        }
        Some(UnwritablePrimaryFailover {
            primary,
            standby,
            member_id: member.id,
            unwritable_for,
            outcome,
        })
    }

    /// Ask the monitor of cluster `service_id` (one of `members`) for the
    /// `decided` failover over `formation`. Connects to the monitor as
    /// [`Self::cluster_health`] reads it, then, holding the service row's
    /// lock (the one every lifecycle action takes before changing its
    /// status, so a Stop cannot begin in between), checks the cluster is
    /// still running, reads the monitor's nodes again, and asks only if the
    /// decision [still holds](decision_still_holds). Every step is bounded
    /// (see [`MONITOR_STEP_TIMEOUT`], [`Self::with_running_cluster_held`]).
    async fn request_promotion_from_monitor(
        &self,
        service_id: i32,
        members: &[service_members::Model],
        standby_member_id: i32,
        decided: &UnwritablePrimaryVerdict,
        formation: &FormationState,
        (episodes, generation): (&UnwritablePrimaryEpisodes, u64),
    ) -> Result<(), UnwritablePrimaryFailoverError> {
        let not_eligible = |reason: String| {
            let (primary, standby) = match decided {
                UnwritablePrimaryVerdict::FailOver { primary, standby } => {
                    (primary.clone(), standby.clone())
                }
                other => (
                    other.primary().unwrap_or_default().to_string(),
                    String::new(),
                ),
            };
            UnwritablePrimaryFailoverError::NotEligible {
                service_id,
                primary,
                standby,
                reason,
            }
        };
        let UnwritablePrimaryVerdict::FailOver { primary, standby } = decided else {
            return Err(not_eligible(format!(
                "no failover was decided ({decided:?})"
            )));
        };
        let unreachable = |reason: String| UnwritablePrimaryFailoverError::MonitorUnreachable {
            service_id,
            reason,
        };
        let monitor = members
            .iter()
            .find(|m| is_role_monitor(&m.role))
            .ok_or_else(|| unreachable("the cluster has no monitor member".to_string()))?;
        let host = control_plane_member_dial_host(
            self.db.as_ref(),
            monitor.node_id,
            &monitor.container_name,
        )
        .await
        .map_err(unreachable)?;
        let port = monitor.port.unwrap_or(5432);
        let conn_str = self.monitor_conn_string(service_id, &host, port).await;
        // Connected, and the monitor told to cancel any statement past
        // the step bound, before the row lock is taken.
        let client = tokio::time::timeout(MONITOR_STEP_TIMEOUT, async {
            let client =
                temps_providers_postgres::query::connect_with_self_signed_tls(&conn_str).await?;
            client
                .batch_execute(&format!(
                    "SET statement_timeout = '{}ms'",
                    MONITOR_STEP_TIMEOUT.as_millis()
                ))
                .await?;
            Ok::<_, tokio_postgres::Error>(client)
        })
        .await
        .map_err(|_| {
            unreachable(format!(
                "connecting to {host}:{port} took over {}s",
                MONITOR_STEP_TIMEOUT.as_secs()
            ))
        })?
        .map_err(|e| {
            unreachable(format!(
                "connecting to {host}:{port} failed: {}",
                super::health::format_pg_error(&e)
            ))
        })?;
        let rejected = |reason: String| UnwritablePrimaryFailoverError::PromotionRejected {
            service_id,
            primary: primary.clone(),
            standby: standby.clone(),
            reason,
        };

        self.with_running_cluster_held(
            service_id,
            Some(standby_member_id),
            &not_eligible,
            |locked_members| async move {
                let rows = client
                    .query(super::health::MONITOR_NODES_QUERY, &[])
                    .await
                    .map_err(|e| {
                        unreachable(format!(
                            "reading its nodes again failed: {}",
                            super::health::format_pg_error(&e)
                        ))
                    })?;
                let now = super::health::monitor_report_from_rows(&rows);
                send_only_while_due(
                    episodes,
                    service_id,
                    generation,
                    decided,
                    formation,
                    &now,
                    // The standbys are ranked on their rows as they are
                    // now, not as they were when the failover was decided.
                    &temps_allows_promoting(&locked_members),
                )
                .map_err(not_eligible)?;
                match request_promotion(&client, standby).await {
                    Ok(true) => Ok(()),
                    Ok(false) => Err(rejected(format!("{standby} is already the primary"))),
                    Err(e) => Err(rejected(super::health::format_pg_error(&e))),
                }
            },
        )
        .await
    }
}

#[cfg(test)]
mod tests;
