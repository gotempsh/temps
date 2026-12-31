// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! In-memory snapshots of every published status page.
//!
//! The public endpoint never touches the database: it looks the slug up in an
//! [`ArcSwap`]ed map and returns pre-serialized bytes. That makes three
//! properties structural rather than a matter of care:
//!
//! - **No query amplification.** Public traffic, including slug enumeration,
//!   costs one hash lookup. An unknown or unpublished slug is simply absent.
//! - **Immediate takedown.** Unpublish/delete remove the entry under the writer
//!   lock before the API call returns.
//! - **Nothing unselected can leak.** A snapshot is assembled only from the
//!   page's selected monitors and the public incident updates that concern
//!   them; there is no code path from a public request to any other row.
//!
//! Snapshots are rebuilt by a background loop every [`REFRESH_INTERVAL`] with a
//! fixed number of batched queries, independent of the number of pages, and
//! per page whenever an admin changes it. Completed UTC days of uptime history
//! are cached per monitor and recomputed once per day, so a refresh scans at
//! most the current day of raw checks.
//!
//! Until the first refresh of a process has finished, the cache cannot tell a
//! published page from an unknown one. A request for either waits for it, up to
//! [`FIRST_LOAD_WAIT`], and is then told to come back ([`PageMiss::NotLoaded`]),
//! never that the page does not exist.
//!
//! Load and bounds: one refresh is ~6 queries per minute (one more while a
//! component counts an address visitors cannot reach) plus one 90-day
//! aggregate per monitor per day. Memory is one snapshot (a few KB of JSON and
//! HTML) per published page plus 90 small counters per selected monitor.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use axum::body::Bytes;
use chrono::{NaiveDate, Utc};
use sea_orm::sea_query::{Expr, Query};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, EntityTrait,
    FromQueryResult, QueryFilter, QueryOrder, Statement, Value,
};
use temps_core::UtcDateTime;
use temps_entities::{status_monitors, status_page_monitors, status_pages};
use tokio::sync::{watch, Mutex};
use tracing::{debug, error, info, warn};

use super::events::{
    incident_events, maintenance_event, newest_events, IncidentSource, MaintenanceSource, PageEvent,
};
use super::feed::render_atom_feed;
use super::render::{render_public_page_html_with, render_unlock_page, PageActions};
use super::service::is_well_formed_slug;
use super::types::{
    PublicComponentStatus, PublicDayStatus, PublicIncident, PublicIncidentSeverity,
    PublicIncidentStatus, PublicIncidentUpdate, PublicMaintenance, PublicMaintenanceStatus,
    PublicStatusComponent, PublicStatusPageResponse, PublicUptimeDay, StatusPageAppearance,
    PUBLIC_HISTORY_DAYS,
};
use crate::services::subscribers::notices::{
    incident_notices, notice_for, PageNotice, NOTICE_WINDOW,
};

/// How often the background loop rebuilds every published snapshot.
pub const REFRESH_INTERVAL: Duration = Duration::from_secs(60);
/// How soon the first refresh of a process is tried again when it fails: no
/// page is served until one succeeds.
const FIRST_LOAD_RETRY: Duration = Duration::from_secs(2);
/// How long a request waits for the first refresh. Usually it needs none of
/// it; the first refresh aggregates each monitor's whole history, so on a slow
/// database it may take longer.
pub const FIRST_LOAD_WAIT: Duration = Duration::from_secs(5);
/// A check older than this no longer counts as the current state.
const CURRENT_STATUS_MAX_AGE_HOURS: i64 = 24;
/// Resolved incidents stay on the public page for this many days: as long as
/// the uptime bars they explain.
const RESOLVED_INCIDENT_RETENTION_DAYS: i64 = PUBLIC_HISTORY_DAYS as i64;
/// Most incidents shown per page (active ones first).
const MAX_INCIDENTS_PER_PAGE: i64 = 50;
/// Most public updates shown per incident.
const MAX_UPDATES_PER_INCIDENT: usize = 20;
/// Most entries in a page's Atom feed.
pub const FEED_ENTRIES: usize = 50;
/// Bound on bind parameters per `IN (...)` list; Postgres allows 65535.
const MAX_IDS_PER_QUERY: usize = 1000;

/// The password of a protected page (ADR 108 D2), as the public routes
/// need it: the version signed into access cookies and the argon2 hash the
/// unlock form is checked against.
#[derive(Debug, Clone)]
pub struct PageGate {
    pub version: i32,
    pub hash: String,
}

/// A published page, ready to serve.
#[derive(Debug)]
pub struct PublishedSnapshot {
    /// Internal bookkeeping only; never serialized.
    pub(crate) status_page_id: i32,
    /// Projects the page shows components of.
    pub(crate) project_ids: HashSet<i32>,
    /// Custom hostnames (#1412) whose ownership is proven. A request tagged by
    /// the proxy with a hostname not in this set gets the 404, so removing a
    /// hostname takes effect here before the proxy's route table reloads.
    pub(crate) custom_hosts: HashSet<String>,
    /// The page's public capability; internal, for building links in mail.
    pub(crate) slug: String,
    /// Heading and look of the page, for the small pages the subscription
    /// links render (confirm, unsubscribe).
    pub(crate) title: String,
    pub(crate) appearance: StatusPageAppearance,
    /// When subscriptions were switched on, `None` while they are off. Only
    /// updates published after it are announced (ADR 108 D2).
    pub(crate) subscriptions_since: Option<UtcDateTime>,
    /// Announcements derived from this snapshot's public incidents, within
    /// [`NOTICE_WINDOW`]. Empty while subscriptions are off.
    pub(crate) notices: Vec<PageNotice>,
    pub json: Bytes,
    pub html: Bytes,
    /// The same page for a custom hostname: identical except that the
    /// subscribe form posts to the hostname's own path.
    pub html_custom_host: Bytes,
    /// The page's Atom feed, for its slug URL and for a custom hostname
    /// (only the links differ).
    pub feed: Bytes,
    pub feed_custom_host: Bytes,
    /// Set when the page needs a password.
    pub(crate) gate: Option<PageGate>,
    /// The newest [`FEED_ENTRIES`] public events, for the feed and webhooks.
    pub(crate) events: Vec<PageEvent>,
    /// The password form a protected page shows instead, for its slug URL
    /// and for a custom hostname. Empty for an open page.
    pub locked_html: Bytes,
    pub locked_html_custom_host: Bytes,
}

impl PublishedSnapshot {
    pub fn status_page_id(&self) -> i32 {
        self.status_page_id
    }

    /// The page's password, when it has one.
    pub fn gate(&self) -> Option<&PageGate> {
        self.gate.as_ref()
    }

    /// The password form to serve, by whether the request came through a
    /// custom hostname.
    pub fn locked_html_for(&self, custom_host: Option<&str>) -> Bytes {
        if custom_host.is_some() {
            self.locked_html_custom_host.clone()
        } else {
            self.locked_html.clone()
        }
    }

    /// Whether the page shows the subscribe form.
    pub fn accepts_subscriptions(&self) -> bool {
        self.subscriptions_since.is_some()
    }

    /// The HTML to serve for a request, by whether it came through a custom
    /// hostname.
    pub fn html_for(&self, custom_host: Option<&str>) -> Bytes {
        if custom_host.is_some() {
            self.html_custom_host.clone()
        } else {
            self.html.clone()
        }
    }

    /// The Atom feed to serve, by whether the request came through a custom
    /// hostname.
    pub fn feed_for(&self, custom_host: Option<&str>) -> Bytes {
        if custom_host.is_some() {
            self.feed_custom_host.clone()
        } else {
            self.feed.clone()
        }
    }

    /// Whether this page may be served for a request tagged with
    /// `custom_host` (the proxy's `x-temps-status-host`), or for an untagged
    /// request to its slug URL.
    pub fn serves_host(&self, custom_host: Option<&str>) -> bool {
        match custom_host {
            None => true,
            Some(host) => self.custom_hosts.contains(host),
        }
    }
}

/// Which pages a rebuild covers.
#[derive(Debug, Clone, Copy)]
enum Scope {
    All,
    Page(i32),
    Project(i32),
}

impl Scope {
    fn covers(self, snapshot: &PublishedSnapshot) -> bool {
        match self {
            Scope::All => true,
            Scope::Page(id) => snapshot.status_page_id == id,
            Scope::Project(id) => snapshot.project_ids.contains(&id),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct DayCounts {
    pub operational: i64,
    pub degraded: i64,
    pub down: i64,
    /// Sum and count of response times of checks that got an answer (down
    /// checks are left out: a timeout is not a response time).
    pub latency_sum_ms: i64,
    pub latency_samples: i64,
}

impl DayCounts {
    fn measured(self) -> i64 {
        self.operational + self.degraded + self.down
    }

    fn add(&mut self, other: DayCounts) {
        self.operational += other.operational;
        self.degraded += other.degraded;
        self.down += other.down;
        self.latency_sum_ms += other.latency_sum_ms;
        self.latency_samples += other.latency_samples;
    }

    fn avg_response_time_ms(self) -> Option<u32> {
        (self.latency_samples > 0).then(|| {
            let avg = self.latency_sum_ms as f64 / self.latency_samples as f64;
            avg.round().clamp(0.0, f64::from(u32::MAX)) as u32
        })
    }
}

/// Completed days of history for one monitor, valid for `computed_on`.
struct MonitorHistory {
    computed_on: NaiveDate,
    past_days: HashMap<NaiveDate, DayCounts>,
}

#[derive(Default)]
struct WriterState {
    history: HashMap<i32, MonitorHistory>,
}

#[derive(Debug, Clone, FromQueryResult)]
pub(crate) struct SelectionRow {
    pub status_page_id: i32,
    pub monitor_id: i32,
    pub display_name: String,
    pub group_name: Option<String>,
    pub project_id: i32,
    pub environment_id: Option<i32>,
    pub is_active: bool,
    /// The component is down while visitors cannot reach its environment.
    /// Already `false` for a monitor the setting does not apply to.
    pub counts_unreachable: bool,
}

#[derive(Debug, Clone, FromQueryResult)]
pub(crate) struct IncidentRow {
    /// The page this row was selected for; an incident appears once per page.
    pub status_page_id: i32,
    pub id: i32,
    pub project_id: i32,
    pub environment_id: Option<i32>,
    pub monitor_id: Option<i32>,
    /// Explicitly public heading, if the admin wrote one.
    pub public_title: Option<String>,
    pub severity: String,
    pub status: String,
    pub started_at: UtcDateTime,
    pub resolved_at: Option<UtcDateTime>,
}

#[derive(Debug, Clone, FromQueryResult)]
pub(crate) struct PublicUpdateRow {
    pub incident_id: i32,
    pub id: i32,
    pub status: String,
    pub message: String,
    pub created_at: UtcDateTime,
    /// When the update became public; announcements count from here.
    pub published_at: UtcDateTime,
}

/// A maintenance window in progress or scheduled, with the page's monitors
/// it covers (only those still on the page).
#[derive(Debug, Clone)]
pub(crate) struct MaintenanceRow {
    pub id: i32,
    pub title: String,
    pub description: Option<String>,
    pub starts_at: UtcDateTime,
    pub ends_at: UtcDateTime,
    pub created_at: UtcDateTime,
    pub monitor_ids: Vec<i32>,
}

#[derive(Debug, FromQueryResult)]
struct MaintenanceMonitorRow {
    status_page_id: i32,
    id: i32,
    title: String,
    description: Option<String>,
    starts_at: UtcDateTime,
    ends_at: UtcDateTime,
    created_at: UtcDateTime,
    monitor_id: i32,
}

#[derive(Debug, FromQueryResult)]
struct DayRow {
    monitor_id: i32,
    bucket: UtcDateTime,
    operational: i64,
    degraded: i64,
    down: i64,
    latency_sum_ms: i64,
    latency_samples: i64,
}

#[derive(Debug, FromQueryResult)]
struct LatestStatusRow {
    monitor_id: i32,
    status: String,
}

/// Everything a set of pages needs, fetched in batched queries.
#[derive(Default)]
pub(crate) struct RefreshData {
    /// Latest check status per monitor (internal vocabulary).
    pub latest_status: HashMap<i32, String>,
    /// Day counts per monitor, past days and today merged.
    pub days: HashMap<i32, HashMap<NaiveDate, DayCounts>>,
    /// Incidents with at least one public update that concern a page's
    /// selection, per status page.
    pub incidents: HashMap<i32, Vec<IncidentRow>>,
    /// Public updates per incident, newest first.
    pub updates: HashMap<i32, Vec<PublicUpdateRow>>,
    /// Maintenance windows in progress or scheduled per status page,
    /// soonest first.
    pub maintenances: HashMap<i32, Vec<MaintenanceRow>>,
    /// Environments visitors cannot get to
    /// ([`load_unreachable_environments`]). Only asked for the environments
    /// of components that count it.
    pub unreachable_environments: HashSet<i32>,
}

/// Why no page is served for a slug.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageMiss {
    /// Unknown, malformed, unpublished, or not served on this hostname.
    NotFound,
    /// The published pages have not been read since this process started, so
    /// the page may or may not exist.
    NotLoaded,
}

pub struct StatusSnapshotCache {
    db: Arc<DatabaseConnection>,
    /// Every published page has been read once.
    loaded: watch::Sender<bool>,
    snapshots: ArcSwap<HashMap<String, Arc<PublishedSnapshot>>>,
    /// Serializes every writer. Mutations commit to the database *before*
    /// taking it, and every rebuild reads the database *after* taking it, so a
    /// background refresh can never re-insert a page that was unpublished
    /// while it ran.
    writer: Mutex<WriterState>,
}

impl StatusSnapshotCache {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self {
            db,
            loaded: watch::channel(false).0,
            snapshots: ArcSwap::from_pointee(HashMap::new()),
            writer: Mutex::new(WriterState::default()),
        }
    }

    /// The published snapshot for `slug`, if any. Lock-free; no I/O.
    pub fn get(&self, slug: &str) -> Option<Arc<PublishedSnapshot>> {
        self.snapshots.load().get(slug).cloned()
    }

    /// The page to serve at `slug` for a request the proxy tagged with
    /// `custom_host`. No I/O; right after a start it waits for the first
    /// refresh, at most [`FIRST_LOAD_WAIT`].
    pub async fn find(
        &self,
        slug: &str,
        custom_host: Option<&str>,
    ) -> Result<Arc<PublishedSnapshot>, PageMiss> {
        // No page has such a slug, loaded or not.
        if !is_well_formed_slug(slug) {
            return Err(PageMiss::NotFound);
        }
        let served = || {
            self.get(slug)
                .filter(|snapshot| snapshot.serves_host(custom_host))
        };
        if let Some(snapshot) = served() {
            return Ok(snapshot);
        }
        if !*self.loaded.borrow() {
            let mut loaded = self.loaded.subscribe();
            if tokio::time::timeout(FIRST_LOAD_WAIT, loaded.wait_for(|loaded| *loaded))
                .await
                .is_err()
            {
                return Err(PageMiss::NotLoaded);
            }
        }
        served().ok_or(PageMiss::NotFound)
    }

    /// Every snapshot being served, for the subscriber dispatcher.
    pub fn all(&self) -> Vec<Arc<PublishedSnapshot>> {
        self.snapshots.load().values().cloned().collect()
    }

    /// Number of published pages currently served.
    pub fn len(&self) -> usize {
        self.snapshots.load().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Rebuild every published page.
    pub async fn refresh_all(&self) -> Result<usize, DbErr> {
        self.rebuild(Scope::All).await
    }

    /// Rebuild one page, removing it if it is no longer published.
    pub async fn refresh_page(&self, status_page_id: i32) -> Result<usize, DbErr> {
        self.rebuild(Scope::Page(status_page_id)).await
    }

    /// Rebuild every page of a project (e.g. after an incident update changed
    /// visibility).
    pub async fn refresh_project(&self, project_id: i32) -> Result<usize, DbErr> {
        self.rebuild(Scope::Project(project_id)).await
    }

    /// Drop the cached completed-day uptime of `monitor_ids`, so the next
    /// rebuild recomputes it (a maintenance window changed what counts).
    pub async fn forget_history(&self, monitor_ids: &[i32]) {
        let mut state = self.writer.lock().await;
        for monitor_id in monitor_ids {
            state.history.remove(monitor_id);
        }
    }

    /// Stop serving a page. Infallible: no database access.
    pub async fn remove_page(&self, status_page_id: i32) {
        let _guard = self.writer.lock().await;
        self.swap_without(Scope::Page(status_page_id));
    }

    /// Stop serving every page showing a component of a project.
    pub async fn remove_project(&self, project_id: i32) {
        let _guard = self.writer.lock().await;
        self.swap_without(Scope::Project(project_id));
    }

    /// Build the public view of `page` as it would be served now, without
    /// publishing it or touching the served snapshots.
    ///
    /// It uses a history of its own rather than the refresh loop's: the
    /// writer lock is never held, so unpublishing or replacing a link never
    /// waits behind a preview, and a draft's monitors never enter the
    /// long-lived cache. A preview therefore reads its page's history (at most
    /// [`super::MAX_MONITORS_PER_STATUS_PAGE`] monitors) in full.
    pub async fn preview(
        &self,
        page: &status_pages::Model,
    ) -> Result<PublicStatusPageResponse, DbErr> {
        let mut state = WriterState::default();
        let now = Utc::now();
        let db = self.db.as_ref();
        let selections = load_selections(db, &[page.id]).await?;
        let monitor_ids: Vec<i32> = selections
            .iter()
            .map(|s| s.monitor_id)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let mut data = load_refresh_data(db, &mut state, &monitor_ids, &[page.id], now).await?;
        data.unreachable_environments = load_unreachable_environments(db, &selections).await?;
        Ok(assemble_public_page(page, &selections, &data, now))
    }

    /// Rebuild forever on [`REFRESH_INTERVAL`]. A failed refresh keeps the
    /// previous snapshots and is retried on the next tick.
    pub async fn run_refresh_loop(self: Arc<Self>) {
        self.load().await;
        let mut interval = tokio::time::interval_at(
            tokio::time::Instant::now() + REFRESH_INTERVAL,
            REFRESH_INTERVAL,
        );
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            match self.refresh_all().await {
                Ok(count) => debug!(published_pages = count, "refreshed public status pages"),
                Err(e) => error!(
                    error = %e,
                    "failed to refresh public status page snapshots; serving the previous ones"
                ),
            }
        }
    }

    /// The first refresh, repeated every [`FIRST_LOAD_RETRY`] until it
    /// succeeds: there are no previous snapshots to serve meanwhile.
    async fn load(&self) {
        let started = std::time::Instant::now();
        loop {
            match self.refresh_all().await {
                Ok(count) => {
                    info!(
                        published_pages = count,
                        elapsed_ms =
                            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                        "loaded the published status pages"
                    );
                    return;
                }
                Err(e) => error!(
                    error = %e,
                    retry_secs = FIRST_LOAD_RETRY.as_secs(),
                    "failed to load the published status pages; they answer 503 until this succeeds"
                ),
            }
            tokio::time::sleep(FIRST_LOAD_RETRY).await;
        }
    }

    fn swap_without(&self, scope: Scope) {
        let current = self.snapshots.load();
        let next: HashMap<String, Arc<PublishedSnapshot>> = current
            .iter()
            .filter(|(_, snapshot)| !scope.covers(snapshot))
            .map(|(slug, snapshot)| (slug.clone(), snapshot.clone()))
            .collect();
        self.snapshots.store(Arc::new(next));
    }

    async fn rebuild(&self, scope: Scope) -> Result<usize, DbErr> {
        let mut state = self.writer.lock().await;
        let now = Utc::now();
        let db = self.db.as_ref();

        let mut query =
            status_pages::Entity::find().filter(status_pages::Column::IsPublished.eq(true));
        query = match scope {
            Scope::All => query,
            Scope::Page(id) => query.filter(status_pages::Column::Id.eq(id)),
            Scope::Project(id) => query.filter(
                status_pages::Column::Id.in_subquery(
                    Query::select()
                        .column((
                            status_page_monitors::Entity,
                            status_page_monitors::Column::StatusPageId,
                        ))
                        .from(status_page_monitors::Entity)
                        .inner_join(
                            status_monitors::Entity,
                            Expr::col((status_monitors::Entity, status_monitors::Column::Id))
                                .equals((
                                    status_page_monitors::Entity,
                                    status_page_monitors::Column::MonitorId,
                                )),
                        )
                        .and_where(
                            Expr::col((
                                status_monitors::Entity,
                                status_monitors::Column::ProjectId,
                            ))
                            .eq(id),
                        )
                        .to_owned(),
                ),
            ),
        };
        let pages = query.order_by_asc(status_pages::Column::Id).all(db).await?;

        let page_ids: Vec<i32> = pages.iter().map(|p| p.id).collect();
        let selections = load_selections(db, &page_ids).await?;
        let monitor_ids: Vec<i32> = selections
            .iter()
            .map(|s| s.monitor_id)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let mut data = load_refresh_data(db, &mut state, &monitor_ids, &page_ids, now).await?;
        data.unreachable_environments = load_unreachable_environments(db, &selections).await?;
        let mut verified_hosts = super::domains::load_verified_hosts(db, &page_ids).await?;
        if matches!(scope, Scope::All) {
            let live: HashSet<i32> = monitor_ids.iter().copied().collect();
            state
                .history
                .retain(|monitor_id, _| live.contains(monitor_id));
        }

        let mut by_page: HashMap<i32, Vec<SelectionRow>> = HashMap::new();
        for selection in selections {
            by_page
                .entry(selection.status_page_id)
                .or_default()
                .push(selection);
        }

        let mut built = Vec::with_capacity(pages.len());
        for page in &pages {
            let page_selections = by_page.remove(&page.id).unwrap_or_default();
            // Every component of this page belonged to projects that were
            // deleted: there is nothing left to show, so it is not served
            // (the console shows the page as having no components).
            if page_selections.is_empty() {
                warn!(
                    status_page_id = page.id,
                    "published status page has no components left; not serving it"
                );
                continue;
            }
            let project_ids: HashSet<i32> = page_selections.iter().map(|s| s.project_id).collect();
            let AssembledPage {
                response,
                notices,
                events,
            } = assemble_page(page, &page_selections, &data, now);
            let base_path = format!("/api/status/{}", page.slug);
            let feed = Bytes::from(render_atom_feed(&page.slug, &response, &events, &base_path));
            let events_for_snapshot = events.clone();
            let feed_custom_host =
                Bytes::from(render_atom_feed(&page.slug, &response, &events, ""));
            let subscriptions_since = subscriptions_since(page);
            let accepts = subscriptions_since.is_some();
            let gate = page.password_hash.clone().map(|hash| PageGate {
                version: page.password_version,
                hash,
            });
            // A protected page has no feed: a feed reader cannot type the
            // password, so the link is not offered.
            let open = gate.is_none();
            let base_subscribe = format!("{base_path}/subscribe");
            let base_feed = format!("{base_path}/feed.atom");
            let html = Bytes::from(render_public_page_html_with(
                &response,
                PageActions {
                    subscribe: accepts.then_some(base_subscribe.as_str()),
                    feed: open.then_some(base_feed.as_str()),
                },
            ));
            let html_custom_host = Bytes::from(render_public_page_html_with(
                &response,
                PageActions {
                    subscribe: accepts.then_some("/subscribe"),
                    feed: open.then_some("/feed.atom"),
                },
            ));
            let (locked_html, locked_html_custom_host) = if open {
                (Bytes::new(), Bytes::new())
            } else {
                (
                    Bytes::from(render_unlock_page(
                        &response.title,
                        &response.appearance,
                        &format!("{base_path}/unlock"),
                        None,
                    )),
                    Bytes::from(render_unlock_page(
                        &response.title,
                        &response.appearance,
                        "/unlock",
                        None,
                    )),
                )
            };
            match serde_json::to_vec(&response) {
                Ok(json) => built.push((
                    page.slug.clone(),
                    Arc::new(PublishedSnapshot {
                        status_page_id: page.id,
                        project_ids,
                        custom_hosts: verified_hosts.remove(&page.id).unwrap_or_default(),
                        slug: page.slug.clone(),
                        title: response.title.clone(),
                        appearance: response.appearance.clone(),
                        subscriptions_since,
                        notices,
                        json: Bytes::from(json),
                        html,
                        html_custom_host,
                        feed,
                        feed_custom_host,
                        gate,
                        events: events_for_snapshot,
                        locked_html,
                        locked_html_custom_host,
                    }),
                )),
                Err(e) => error!(
                    status_page_id = page.id,
                    error = %e,
                    "failed to serialize public status page snapshot; page will not be served"
                ),
            }
        }

        let count = built.len();
        let mut next: HashMap<String, Arc<PublishedSnapshot>> = match scope {
            Scope::All => HashMap::with_capacity(count),
            _ => self
                .snapshots
                .load()
                .iter()
                .filter(|(_, snapshot)| !scope.covers(snapshot))
                .map(|(slug, snapshot)| (slug.clone(), snapshot.clone()))
                .collect(),
        };
        next.extend(built);
        self.snapshots.store(Arc::new(next));

        if matches!(scope, Scope::All) {
            // After the store: whoever waits for this reads the pages next.
            self.loaded.send_replace(true);
        } else {
            info!(scope = ?scope, published = count, "rebuilt public status page snapshots");
        }
        Ok(count)
    }
}

fn placeholders(first: usize, count: usize) -> String {
    (first..first + count)
        .map(|i| format!("${i}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn id_values(ids: &[i32]) -> Vec<Value> {
    ids.iter().map(|id| Value::from(*id)).collect()
}

async fn load_selections(
    db: &DatabaseConnection,
    page_ids: &[i32],
) -> Result<Vec<SelectionRow>, DbErr> {
    let mut rows = Vec::new();
    for chunk in page_ids.chunks(MAX_IDS_PER_QUERY) {
        // A project being deleted is marked `is_deleted` before its rows are
        // removed; its components leave every page at once, even if that
        // removal fails part-way.
        let sql = format!(
            r#"
            SELECT spm.status_page_id, spm.monitor_id, spm.display_name, spm.group_name,
                   sm.project_id, sm.environment_id, sm.is_active,
                   (spm.counts_unreachable AND sm.is_managed AND sm.check_kind = 'environment')
                       AS counts_unreachable
            FROM status_page_monitors spm
            JOIN status_monitors sm ON sm.id = spm.monitor_id
            JOIN projects p ON p.id = sm.project_id AND NOT p.is_deleted
            WHERE spm.status_page_id IN ({})
            ORDER BY spm.status_page_id, spm.position, spm.id
            "#,
            placeholders(1, chunk.len())
        );
        rows.extend(
            SelectionRow::find_by_statement(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                &sql,
                id_values(chunk),
            ))
            .all(db)
            .await?,
        );
    }
    Ok(rows)
}

/// Which environments of the components that count it visitors cannot get
/// to right now. Either of:
///
/// - an address a way in was set up for is not reachable, and none is;
/// - an address that was open from the internet is not reachable, and none
///   that is reachable is open from there. One that only opens on a private
///   network does not hide what visitors of a public page lost. One whose
///   row does not say who it is open to (it is from before `extent` was
///   recorded) may be open to them, so it counts as if it were.
///
/// Only the environments leave this function: which addresses they have, and
/// that some are private, is not for visitors. Read from the newest
/// transition of each address
/// (`reachability_transitions`), which the reachability checks keep current
/// while the environment's monitor runs. An environment with nothing set up
/// has no rows and is never an outage here.
async fn load_unreachable_environments(
    db: &DatabaseConnection,
    selections: &[SelectionRow],
) -> Result<HashSet<i32>, DbErr> {
    let mut environment_ids: Vec<i32> = selections
        .iter()
        .filter(|selection| selection.counts_unreachable && selection.is_active)
        .filter_map(|selection| selection.environment_id)
        .collect();
    environment_ids.sort_unstable();
    environment_ids.dedup();
    let mut unreachable = HashSet::new();
    for chunk in environment_ids.chunks(MAX_IDS_PER_QUERY) {
        let sql = format!(
            r#"
            SELECT environment_id
            FROM (
                SELECT DISTINCT ON (environment_id, address) environment_id, state, extent
                FROM reachability_transitions
                WHERE environment_id IN ({})
                ORDER BY environment_id, address, at DESC, id DESC
            ) latest
            GROUP BY environment_id
            HAVING (bool_or(state = 'not_reachable') AND NOT bool_or(state = 'reachable'))
                OR (bool_or(state = 'not_reachable' AND extent = 'internet')
                    AND NOT bool_or(state = 'reachable'
                                    AND (extent IS NULL OR extent = 'internet')))
            "#,
            placeholders(1, chunk.len())
        );
        for row in db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                &sql,
                id_values(chunk),
            ))
            .await?
        {
            unreachable.insert(row.try_get::<i32>("", "environment_id")?);
        }
    }
    Ok(unreachable)
}

async fn load_day_counts(
    db: &DatabaseConnection,
    monitor_ids: &[i32],
    from: UtcDateTime,
    to: UtcDateTime,
) -> Result<HashMap<i32, HashMap<NaiveDate, DayCounts>>, DbErr> {
    let mut result: HashMap<i32, HashMap<NaiveDate, DayCounts>> = HashMap::new();
    for chunk in monitor_ids.chunks(MAX_IDS_PER_QUERY) {
        let n = chunk.len();
        let sql = format!(
            r#"
            SELECT monitor_id, bucket, operational, degraded, down,
                   latency_sum_ms, latency_samples
            FROM (
                SELECT monitor_id,
                       date_trunc('day', checked_at AT TIME ZONE 'UTC') AT TIME ZONE 'UTC' AS bucket,
                       COUNT(*) FILTER (WHERE status = 'operational') AS operational,
                       COUNT(*) FILTER (WHERE status IN ('degraded', 'partial_outage')) AS degraded,
                       COUNT(*) FILTER (WHERE status IN ('down', 'major_outage')) AS down,
                       COALESCE(SUM(response_time_ms) FILTER (
                           WHERE status NOT IN ('down', 'major_outage')
                       ), 0)::BIGINT AS latency_sum_ms,
                       COUNT(response_time_ms) FILTER (
                           WHERE status NOT IN ('down', 'major_outage')
                       ) AS latency_samples
                FROM status_checks c
                WHERE c.monitor_id IN ({})
                  AND c.checked_at >= ${}
                  AND c.checked_at < ${}
                  -- Checks taken during a maintenance window of a page that
                  -- still shows the monitor are not counted (ADR 108 D2). A
                  -- cancelled window counts until it was cancelled.
                  AND NOT EXISTS (
                      SELECT 1
                      FROM status_page_maintenance_monitors mm
                      JOIN status_page_maintenances m ON m.id = mm.maintenance_id
                      JOIN status_page_monitors spm
                        ON spm.status_page_id = m.status_page_id
                       AND spm.monitor_id = mm.monitor_id
                      WHERE mm.monitor_id = c.monitor_id
                        AND c.checked_at >= m.starts_at
                        AND c.checked_at < LEAST(m.ends_at, COALESCE(m.cancelled_at, m.ends_at))
                  )
                GROUP BY monitor_id, bucket
            ) sub
            "#,
            placeholders(1, n),
            n + 1,
            n + 2
        );
        let mut values = id_values(chunk);
        values.push(from.into());
        values.push(to.into());
        let rows = DayRow::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            &sql,
            values,
        ))
        .all(db)
        .await?;
        for row in rows {
            result.entry(row.monitor_id).or_default().insert(
                row.bucket.date_naive(),
                DayCounts {
                    operational: row.operational,
                    degraded: row.degraded,
                    down: row.down,
                    latency_sum_ms: row.latency_sum_ms,
                    latency_samples: row.latency_samples,
                },
            );
        }
    }
    Ok(result)
}

async fn load_refresh_data(
    db: &DatabaseConnection,
    state: &mut WriterState,
    monitor_ids: &[i32],
    page_ids: &[i32],
    now: UtcDateTime,
) -> Result<RefreshData, DbErr> {
    let mut data = RefreshData::default();
    if monitor_ids.is_empty() && page_ids.is_empty() {
        return Ok(data);
    }

    let today = now.date_naive();
    let today_start = day_start(today);
    let history_start = day_start(today - chrono::Days::new(u64::from(PUBLIC_HISTORY_DAYS - 1)));

    // Completed days: recompute only for monitors whose cached history is
    // from an earlier day (or missing).
    let stale: Vec<i32> = monitor_ids
        .iter()
        .copied()
        .filter(|id| {
            state
                .history
                .get(id)
                .is_none_or(|history| history.computed_on != today)
        })
        .collect();
    if !stale.is_empty() {
        let mut past = load_day_counts(db, &stale, history_start, today_start).await?;
        for monitor_id in stale {
            state.history.insert(
                monitor_id,
                MonitorHistory {
                    computed_on: today,
                    past_days: past.remove(&monitor_id).unwrap_or_default(),
                },
            );
        }
    }

    // Today: a few hundred raw rows per monitor at most.
    let mut today_counts = if monitor_ids.is_empty() {
        HashMap::new()
    } else {
        load_day_counts(
            db,
            monitor_ids,
            today_start,
            now + chrono::Duration::seconds(1),
        )
        .await?
    };
    for monitor_id in monitor_ids {
        let mut days = state
            .history
            .get(monitor_id)
            .map(|history| history.past_days.clone())
            .unwrap_or_default();
        if let Some(today_days) = today_counts.remove(monitor_id) {
            for (day, counts) in today_days {
                days.entry(day).or_default().add(counts);
            }
        }
        data.days.insert(*monitor_id, days);
    }

    let since = now - chrono::Duration::hours(CURRENT_STATUS_MAX_AGE_HOURS);
    for chunk in monitor_ids.chunks(MAX_IDS_PER_QUERY) {
        let n = chunk.len();
        let sql = format!(
            r#"
            SELECT DISTINCT ON (monitor_id) monitor_id, status
            FROM status_checks
            WHERE monitor_id IN ({}) AND checked_at >= ${}
            ORDER BY monitor_id, checked_at DESC
            "#,
            placeholders(1, n),
            n + 1
        );
        let mut values = id_values(chunk);
        values.push(since.into());
        for row in LatestStatusRow::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            &sql,
            values,
        ))
        .all(db)
        .await?
        {
            data.latest_status.insert(row.monitor_id, row.status);
        }
    }

    let cutoff = now - chrono::Duration::days(RESOLVED_INCIDENT_RETENTION_DAYS);
    let mut incident_ids = Vec::new();
    for chunk in page_ids.chunks(MAX_IDS_PER_QUERY) {
        let n = chunk.len();
        // Select per page, after applying that page's monitor selection, and
        // rank active incidents ahead of resolved history, so the per-page
        // limit can never push an active incident off the page.
        let sql = format!(
            r#"
            WITH sel AS (
                SELECT spm.status_page_id, spm.monitor_id, sm.environment_id, sm.project_id
                FROM status_page_monitors spm
                JOIN status_monitors sm ON sm.id = spm.monitor_id
                JOIN projects pr ON pr.id = sm.project_id AND NOT pr.is_deleted
                WHERE spm.status_page_id IN ({})
            ),
            pages AS (
                SELECT DISTINCT status_page_id, project_id FROM sel
            ),
            candidates AS (
                SELECT p.status_page_id, i.id, i.project_id, i.environment_id,
                       i.monitor_id, i.public_title, i.severity, i.status,
                       i.started_at, i.resolved_at
                FROM pages p
                JOIN status_incidents i ON i.project_id = p.project_id
                WHERE (i.status <> 'resolved' OR i.resolved_at >= ${} OR i.started_at >= ${})
                  AND (
                      (i.monitor_id IS NOT NULL AND EXISTS (
                          SELECT 1 FROM sel s
                          WHERE s.status_page_id = p.status_page_id
                            AND s.monitor_id = i.monitor_id))
                      OR (i.monitor_id IS NULL AND i.environment_id IS NULL)
                      OR (i.monitor_id IS NULL AND EXISTS (
                          SELECT 1 FROM sel s
                          WHERE s.status_page_id = p.status_page_id
                            AND s.environment_id = i.environment_id))
                  )
                  AND EXISTS (
                      SELECT 1 FROM status_incident_updates u
                      WHERE u.incident_id = i.id AND u.is_public AND NOT u.is_system
                  )
            )
            SELECT status_page_id, id, project_id, environment_id, monitor_id, public_title,
                   severity, status, started_at, resolved_at
            FROM (
                SELECT candidates.*,
                       ROW_NUMBER() OVER (
                           PARTITION BY status_page_id
                           ORDER BY (status = 'resolved'), started_at DESC, id DESC
                       ) AS rn
                FROM candidates
            ) ranked
            WHERE rn <= ${}
            ORDER BY status_page_id, started_at DESC, id DESC
            "#,
            placeholders(1, n),
            n + 1,
            n + 2,
            n + 3
        );
        let mut values = id_values(chunk);
        values.push(cutoff.into());
        values.push(cutoff.into());
        values.push(MAX_INCIDENTS_PER_PAGE.into());
        for row in IncidentRow::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            &sql,
            values,
        ))
        .all(db)
        .await?
        {
            incident_ids.push(row.id);
            data.incidents
                .entry(row.status_page_id)
                .or_default()
                .push(row);
        }
    }
    incident_ids.sort_unstable();
    incident_ids.dedup();

    for chunk in incident_ids.chunks(MAX_IDS_PER_QUERY) {
        let n = chunk.len();
        // The per-incident limit is applied in SQL so a long-running incident
        // never makes a refresh read its whole history.
        let sql = format!(
            r#"
            SELECT incident_id, id, status, message, created_at,
                   COALESCE(published_at, created_at) AS published_at
            FROM (
                SELECT incident_id, status, message, created_at, published_at, id,
                       ROW_NUMBER() OVER (
                           PARTITION BY incident_id ORDER BY created_at DESC, id DESC
                       ) AS rn
                FROM status_incident_updates
                WHERE is_public AND NOT is_system AND incident_id IN ({})
            ) ranked
            WHERE rn <= ${}
            ORDER BY incident_id, created_at DESC, id DESC
            "#,
            placeholders(1, n),
            n + 1
        );
        let mut values = id_values(chunk);
        values.push((MAX_UPDATES_PER_INCIDENT as i64).into());
        for row in PublicUpdateRow::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            &sql,
            values,
        ))
        .all(db)
        .await?
        {
            data.updates.entry(row.incident_id).or_default().push(row);
        }
    }

    for chunk in page_ids.chunks(MAX_IDS_PER_QUERY) {
        let n = chunk.len();
        // At most `MAX_OPEN_PER_PAGE` windows per page, each over at most the
        // page's monitors.
        let sql = format!(
            r#"
            SELECT m.status_page_id, m.id, m.title, m.description, m.starts_at, m.ends_at,
                   m.created_at, mm.monitor_id
            FROM status_page_maintenances m
            JOIN status_page_maintenance_monitors mm ON mm.maintenance_id = m.id
            JOIN status_page_monitors spm
              ON spm.status_page_id = m.status_page_id AND spm.monitor_id = mm.monitor_id
            WHERE m.status_page_id IN ({})
              AND m.cancelled_at IS NULL
              AND m.ends_at > ${}
            ORDER BY m.status_page_id, m.starts_at, m.id, mm.monitor_id
            "#,
            placeholders(1, n),
            n + 1
        );
        let mut values = id_values(chunk);
        values.push(now.into());
        for row in MaintenanceMonitorRow::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            &sql,
            values,
        ))
        .all(db)
        .await?
        {
            let windows = data.maintenances.entry(row.status_page_id).or_default();
            match windows.last_mut() {
                Some(window) if window.id == row.id => window.monitor_ids.push(row.monitor_id),
                _ => windows.push(MaintenanceRow {
                    id: row.id,
                    title: row.title,
                    description: row.description,
                    starts_at: row.starts_at,
                    ends_at: row.ends_at,
                    created_at: row.created_at,
                    monitor_ids: vec![row.monitor_id],
                }),
            }
        }
    }

    Ok(data)
}

fn day_start(day: NaiveDate) -> UtcDateTime {
    day.and_time(chrono::NaiveTime::MIN).and_utc()
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

fn uptime_percentage(counts: DayCounts) -> Option<f64> {
    let measured = counts.measured();
    (measured > 0).then(|| round2(counts.operational as f64 / measured as f64 * 100.0))
}

pub(crate) fn day_status(counts: DayCounts) -> PublicDayStatus {
    match uptime_percentage(counts) {
        None => PublicDayStatus::NoData,
        Some(pct) if counts.down > 0 && pct < 95.0 => PublicDayStatus::Outage,
        Some(_) if counts.down > 0 || counts.degraded > 0 => PublicDayStatus::Degraded,
        Some(_) => PublicDayStatus::Operational,
    }
}

/// When subscriptions were switched on, if they are on. A page switched on
/// without a recorded time announces nothing from before now.
fn subscriptions_since(page: &status_pages::Model) -> Option<UtcDateTime> {
    page.subscriptions_enabled
        .then(|| page.subscriptions_enabled_at.unwrap_or_else(Utc::now))
}

/// The public view of a page and the announcements derived from it.
pub(crate) struct AssembledPage {
    pub response: PublicStatusPageResponse,
    pub notices: Vec<PageNotice>,
    /// The newest [`FEED_ENTRIES`] events, for the Atom feed.
    pub events: Vec<PageEvent>,
}

/// Build the public view of one page from pre-fetched data. Pure: everything
/// it can publish is passed in, so tests can assert what reaches the output.
pub(crate) fn assemble_public_page(
    page: &status_pages::Model,
    selections: &[SelectionRow],
    data: &RefreshData,
    now: UtcDateTime,
) -> PublicStatusPageResponse {
    assemble_page(page, selections, data, now).response
}

/// [`assemble_public_page`] plus the subscriber notices: built from the
/// assembled public incidents, never from the rows behind them, so a notice
/// can only say what the page says.
pub(crate) fn assemble_page(
    page: &status_pages::Model,
    selections: &[SelectionRow],
    data: &RefreshData,
    now: UtcDateTime,
) -> AssembledPage {
    let appearance = StatusPageAppearance::from_model(page);
    let today = now.date_naive();
    let first_day = today - chrono::Days::new(u64::from(PUBLIC_HISTORY_DAYS - 1));
    let incidents = public_incidents(page.id, selections, data, now);
    let maintenances = public_maintenances(page.id, selections, data, now);
    let in_maintenance: HashSet<i32> = maintenances
        .iter()
        .filter(|m| m.public.status == PublicMaintenanceStatus::InProgress)
        .flat_map(|m| m.monitor_ids.iter().copied())
        .collect();

    let empty_days = HashMap::new();
    let components: Vec<PublicStatusComponent> = selections
        .iter()
        .map(|selection| {
            let monitor_days = data.days.get(&selection.monitor_id).unwrap_or(&empty_days);
            let mut total = DayCounts::default();
            let mut latest_latency = None;
            let days: Vec<PublicUptimeDay> = first_day
                .iter_days()
                .take(PUBLIC_HISTORY_DAYS as usize)
                .map(|day| {
                    let counts = monitor_days.get(&day).copied().unwrap_or_default();
                    total.add(counts);
                    let latency = counts.avg_response_time_ms();
                    if latency.is_some() {
                        latest_latency = latency;
                    }
                    PublicUptimeDay {
                        date: day.format("%Y-%m-%d").to_string(),
                        status: day_status(counts),
                        uptime_percentage: uptime_percentage(counts)
                            .filter(|_| appearance.show_uptime_percentage),
                        avg_response_time_ms: latency.filter(|_| appearance.show_response_times),
                        // Hiding uptime hides the counts it is computed from.
                        total_checks: appearance
                            .show_uptime_percentage
                            .then_some(clamp_count(counts.measured())),
                        failed_checks: appearance
                            .show_uptime_percentage
                            .then_some(clamp_count(counts.down)),
                        degraded_checks: appearance
                            .show_uptime_percentage
                            .then_some(clamp_count(counts.degraded)),
                        incidents: incidents
                            .iter()
                            .filter(|i| i.affects(selection.monitor_id) && i.overlaps(day, today))
                            .map(|i| i.public.title.clone())
                            .collect(),
                    }
                })
                .collect();
            let status = if selection.is_active && in_maintenance.contains(&selection.monitor_id) {
                PublicComponentStatus::Maintenance
            } else if selection.is_active && cannot_be_reached(selection, data) {
                // The app answers this server, and visitors cannot get to
                // it: for the public that is an outage.
                PublicComponentStatus::Outage
            } else if selection.is_active {
                data.latest_status
                    .get(&selection.monitor_id)
                    .map(|s| PublicComponentStatus::from_check_status(s))
                    .unwrap_or(PublicComponentStatus::Unknown)
            } else {
                PublicComponentStatus::Unknown
            };
            PublicStatusComponent {
                name: selection.display_name.clone(),
                group: selection.group_name.clone(),
                status,
                uptime_percentage: uptime_percentage(total)
                    .filter(|_| appearance.show_uptime_percentage),
                avg_response_time_ms: latest_latency.filter(|_| appearance.show_response_times),
                days,
            }
        })
        .collect();

    let maintenance_events: Vec<PageEvent> = maintenances
        .iter()
        .map(|m| {
            maintenance_event(&MaintenanceSource {
                maintenance_id: m.id,
                created_at: m.created_at,
                maintenance: &m.public,
            })
        })
        .collect();
    let notices = match subscriptions_since(page) {
        Some(since) => {
            let since = since.max(now - NOTICE_WINDOW);
            let mut notices: Vec<PageNotice> = incidents
                .iter()
                .flat_map(|incident| {
                    incident_notices(
                        &page.title,
                        &IncidentSource {
                            incident_id: incident.incident_id,
                            update_ids: &incident.update_ids,
                            update_published_at: &incident.update_published_at,
                            incident: &incident.public,
                        },
                        since,
                        now,
                    )
                })
                .collect();
            notices.extend(
                maintenance_events
                    .iter()
                    .filter(|e| e.published_at >= since && e.published_at <= now)
                    .map(|e| notice_for(&page.title, e.clone())),
            );
            notices
        }
        None => Vec::new(),
    };
    let events = newest_events(
        incidents
            .iter()
            .flat_map(|incident| {
                incident_events(&IncidentSource {
                    incident_id: incident.incident_id,
                    update_ids: &incident.update_ids,
                    update_published_at: &incident.update_published_at,
                    incident: &incident.public,
                })
            })
            .chain(maintenance_events)
            .collect(),
        FEED_ENTRIES,
    );
    let incidents: Vec<PublicIncident> = incidents.into_iter().map(|i| i.public).collect();
    let maintenances: Vec<PublicMaintenance> = maintenances.into_iter().map(|m| m.public).collect();

    let mut status = components
        .iter()
        .map(|c| c.status)
        .filter(|s| *s != PublicComponentStatus::Unknown)
        .max()
        .unwrap_or(PublicComponentStatus::Unknown);
    for incident in incidents
        .iter()
        .filter(|i| i.status != PublicIncidentStatus::Resolved)
    {
        let floor = match incident.severity {
            PublicIncidentSeverity::Critical => PublicComponentStatus::Outage,
            PublicIncidentSeverity::Major | PublicIncidentSeverity::Minor => {
                PublicComponentStatus::Degraded
            }
        };
        status = status.max(floor);
    }

    AssembledPage {
        response: PublicStatusPageResponse {
            title: page.title.clone(),
            description: page.description.clone(),
            appearance,
            status,
            components,
            incidents,
            maintenances,
            history_days: PUBLIC_HISTORY_DAYS,
            generated_at: now,
        },
        notices,
        events,
    }
}

/// The component counts an unreachable environment as an outage, and its
/// environment is one.
fn cannot_be_reached(selection: &SelectionRow, data: &RefreshData) -> bool {
    selection.counts_unreachable
        && selection
            .environment_id
            .is_some_and(|id| data.unreachable_environments.contains(&id))
}

fn clamp_count(count: i64) -> u32 {
    u32::try_from(count.max(0)).unwrap_or(u32::MAX)
}

/// A public incident plus which of the page's monitors it concerns, for
/// marking the days it covers on those components' bars.
struct AssembledIncident {
    public: PublicIncident,
    incident_id: i32,
    /// Ids of `public.updates`, in the same order.
    update_ids: Vec<i32>,
    /// When each of `public.updates` became public, in the same order.
    update_published_at: Vec<UtcDateTime>,
    /// `None` when the incident concerns every component of the page.
    monitor_ids: Option<HashSet<i32>>,
    started_on: NaiveDate,
    resolved_on: Option<NaiveDate>,
}

impl AssembledIncident {
    fn affects(&self, monitor_id: i32) -> bool {
        self.monitor_ids
            .as_ref()
            .is_none_or(|ids| ids.contains(&monitor_id))
    }

    fn overlaps(&self, day: NaiveDate, today: NaiveDate) -> bool {
        self.started_on <= day && day <= self.resolved_on.unwrap_or(today)
    }
}

/// A public maintenance window plus the ids behind it.
struct AssembledMaintenance {
    public: PublicMaintenance,
    id: i32,
    created_at: UtcDateTime,
    monitor_ids: Vec<i32>,
}

/// The page's open maintenance windows, soonest first, naming only the
/// covered components this page shows. A window none of whose monitors is
/// on the page any more is left out.
fn public_maintenances(
    status_page_id: i32,
    selections: &[SelectionRow],
    data: &RefreshData,
    now: UtcDateTime,
) -> Vec<AssembledMaintenance> {
    let Some(windows) = data.maintenances.get(&status_page_id) else {
        return Vec::new();
    };
    windows
        .iter()
        .filter(|window| window.ends_at > now)
        .filter_map(|window| {
            let covered: HashSet<i32> = window.monitor_ids.iter().copied().collect();
            let mut affected: Vec<String> = Vec::new();
            for selection in selections
                .iter()
                .filter(|s| covered.contains(&s.monitor_id))
            {
                if !affected.contains(&selection.display_name) {
                    affected.push(selection.display_name.clone());
                }
            }
            if affected.is_empty() {
                return None;
            }
            Some(AssembledMaintenance {
                public: PublicMaintenance {
                    title: window.title.clone(),
                    description: window.description.clone(),
                    status: if window.starts_at <= now {
                        PublicMaintenanceStatus::InProgress
                    } else {
                        PublicMaintenanceStatus::Scheduled
                    },
                    starts_at: window.starts_at,
                    ends_at: window.ends_at,
                    affected_components: affected,
                },
                id: window.id,
                created_at: window.created_at,
                monitor_ids: window.monitor_ids.clone(),
            })
        })
        .collect()
}

/// Incidents selected for `status_page_id` that concern this page's selection
/// and have at least one public update. The query already applies these
/// rules; they are re-applied here so the output never depends on it alone.
///
/// - linked to a monitor: shown only if that monitor is selected;
/// - linked to an environment only: shown only if a selected monitor watches
///   that environment;
/// - project-wide: shown on every page with a component of the project,
///   affecting that project's components (all of them when the page shows
///   nothing else).
fn public_incidents(
    status_page_id: i32,
    selections: &[SelectionRow],
    data: &RefreshData,
    now: UtcDateTime,
) -> Vec<AssembledIncident> {
    let Some(incidents) = data.incidents.get(&status_page_id) else {
        return Vec::new();
    };
    let names_by_monitor: BTreeMap<i32, &str> = selections
        .iter()
        .map(|s| (s.monitor_id, s.display_name.as_str()))
        .collect();

    incidents
        .iter()
        .filter_map(|incident| {
            let (affected, monitor_ids): (Vec<String>, Option<HashSet<i32>>) =
                match (incident.monitor_id, incident.environment_id) {
                    (Some(monitor_id), _) => (
                        vec![names_by_monitor.get(&monitor_id)?.to_string()],
                        Some(HashSet::from([monitor_id])),
                    ),
                    (None, Some(environment_id)) => {
                        let matching: Vec<&SelectionRow> = selections
                            .iter()
                            .filter(|s| s.environment_id == Some(environment_id))
                            .collect();
                        if matching.is_empty() {
                            return None;
                        }
                        (
                            matching.iter().map(|s| s.display_name.clone()).collect(),
                            Some(matching.iter().map(|s| s.monitor_id).collect()),
                        )
                    }
                    (None, None) => {
                        let matching: Vec<&SelectionRow> = selections
                            .iter()
                            .filter(|s| s.project_id == incident.project_id)
                            .collect();
                        if matching.is_empty() {
                            return None;
                        }
                        if matching.len() == selections.len() {
                            (Vec::new(), None)
                        } else {
                            (
                                matching.iter().map(|s| s.display_name.clone()).collect(),
                                Some(matching.iter().map(|s| s.monitor_id).collect()),
                            )
                        }
                    }
                };
            let rows = data.updates.get(&incident.id)?;
            let update_ids: Vec<i32> = rows.iter().map(|u| u.id).collect();
            let update_published_at: Vec<UtcDateTime> =
                rows.iter().map(|u| u.published_at).collect();
            let updates: Vec<PublicIncidentUpdate> = rows
                .iter()
                .map(|u| PublicIncidentUpdate {
                    status: PublicIncidentStatus::from_internal(&u.status),
                    message: u.message.clone(),
                    created_at: u.created_at,
                })
                .collect();
            let latest = updates.first()?;
            let resolved = incident.status == "resolved";
            let severity = PublicIncidentSeverity::from_internal(&incident.severity);
            let resolved_at = if resolved { incident.resolved_at } else { None };
            Some(AssembledIncident {
                public: PublicIncident {
                    title: incident
                        .public_title
                        .as_deref()
                        .map(str::trim)
                        .filter(|t| !t.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| severity.heading().to_string()),
                    severity,
                    status: if resolved {
                        PublicIncidentStatus::Resolved
                    } else {
                        latest.status
                    },
                    affected_components: affected,
                    started_at: incident.started_at,
                    resolved_at,
                    updates,
                },
                incident_id: incident.id,
                update_ids,
                update_published_at,
                monitor_ids,
                started_on: incident.started_at.date_naive(),
                // A resolved incident without a timestamp ends the day it
                // started rather than running to today.
                resolved_on: resolved.then(|| {
                    resolved_at
                        .unwrap_or(incident.started_at)
                        .min(now)
                        .date_naive()
                }),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    /// Fixed clock: whole seconds, so no timestamp can accidentally contain
    /// the id digits the leak test searches for.
    fn now() -> UtcDateTime {
        Utc.with_ymd_and_hms(2026, 10, 11, 12, 0, 0)
            .single()
            .expect("valid fixed timestamp")
    }

    fn page() -> status_pages::Model {
        let now = now();
        status_pages::Model {
            id: 7,
            slug: "0123456789abcdef0123456789abcdef".to_string(),
            title: "Public title".to_string(),
            description: None,
            is_published: true,
            published_at: Some(now),
            theme: "auto".to_string(),
            accent_color: None,
            logo_url: None,
            website_url: None,
            show_uptime_percentage: true,
            show_response_times: true,
            subscriptions_enabled: false,
            subscriptions_enabled_at: None,
            subscription_sender: None,
            subscription_sender_scoped: false,
            password_hash: None,
            password_version: 0,
            created_at: now,
            updated_at: now,
        }
    }

    fn selection(monitor_id: i32, name: &str, environment_id: Option<i32>) -> SelectionRow {
        SelectionRow {
            status_page_id: 7,
            monitor_id,
            display_name: name.to_string(),
            group_name: None,
            project_id: 3,
            environment_id,
            is_active: true,
            counts_unreachable: false,
        }
    }

    fn in_project(mut row: SelectionRow, project_id: i32) -> SelectionRow {
        row.project_id = project_id;
        row
    }

    fn incident(id: i32, monitor_id: Option<i32>, environment_id: Option<i32>) -> IncidentRow {
        IncidentRow {
            status_page_id: 7,
            id,
            project_id: 3,
            environment_id,
            monitor_id,
            public_title: None,
            severity: "major".to_string(),
            status: "investigating".to_string(),
            started_at: now(),
            resolved_at: None,
        }
    }

    fn update(incident_id: i32, message: &str) -> PublicUpdateRow {
        PublicUpdateRow {
            incident_id,
            id: incident_id * 100,
            status: "identified".to_string(),
            message: message.to_string(),
            created_at: now(),
            published_at: now(),
        }
    }

    #[test]
    fn day_status_thresholds() {
        let none = DayCounts::default();
        assert_eq!(day_status(none), PublicDayStatus::NoData);
        let clean = DayCounts {
            operational: 100,
            ..Default::default()
        };
        assert_eq!(day_status(clean), PublicDayStatus::Operational);
        let blip = DayCounts {
            operational: 99,
            down: 1,
            ..Default::default()
        };
        assert_eq!(day_status(blip), PublicDayStatus::Degraded);
        let outage = DayCounts {
            operational: 50,
            down: 50,
            ..Default::default()
        };
        assert_eq!(day_status(outage), PublicDayStatus::Outage);
        let slow = DayCounts {
            degraded: 10,
            ..Default::default()
        };
        assert_eq!(day_status(slow), PublicDayStatus::Degraded);
    }

    #[test]
    fn components_cover_exactly_the_history_window_with_display_names() {
        let now = now();
        let mut data = RefreshData::default();
        data.latest_status.insert(1, "major_outage".to_string());
        data.days.insert(
            1,
            HashMap::from([(
                now.date_naive(),
                DayCounts {
                    operational: 3,
                    down: 1,
                    ..Default::default()
                },
            )]),
        );
        let out = assemble_public_page(&page(), &[selection(1, "API", None)], &data, now);
        assert_eq!(out.components.len(), 1);
        let component = &out.components[0];
        assert_eq!(component.name, "API");
        assert_eq!(component.status, PublicComponentStatus::Outage);
        assert_eq!(component.days.len(), PUBLIC_HISTORY_DAYS as usize);
        assert_eq!(
            component.days.last().map(|d| d.date.clone()),
            Some(now.date_naive().format("%Y-%m-%d").to_string())
        );
        assert_eq!(component.uptime_percentage, Some(75.0));
        assert_eq!(out.status, PublicComponentStatus::Outage);
    }

    /// The app answers this server (its monitor is operational) and visitors
    /// cannot get to it. A component that counts that shows an outage; one
    /// whose owner turned it off shows what the monitor says.
    #[test]
    fn a_component_that_counts_it_shows_an_outage_while_visitors_cannot_get_in() {
        let now = now();
        let mut data = RefreshData::default();
        for monitor_id in [1, 2, 3, 4] {
            data.latest_status
                .insert(monitor_id, "operational".to_string());
        }
        data.days.insert(
            1,
            HashMap::from([(
                now.date_naive(),
                DayCounts {
                    operational: 4,
                    ..Default::default()
                },
            )]),
        );
        data.unreachable_environments.insert(10);
        let counts = |mut row: SelectionRow| {
            row.counts_unreachable = true;
            row
        };
        let mut paused = counts(selection(4, "Paused", Some(10)));
        paused.is_active = false;
        let out = assemble_public_page(
            &page(),
            &[
                counts(selection(1, "Shop", Some(10))),
                // Turned off by the page's owner.
                selection(2, "Shop, not counted", Some(10)),
                // Counts it, and its own environment is reachable.
                counts(selection(3, "Docs", Some(11))),
                paused,
            ],
            &data,
            now,
        );
        assert_eq!(out.components[0].status, PublicComponentStatus::Outage);
        assert_eq!(out.components[1].status, PublicComponentStatus::Operational);
        assert_eq!(out.components[2].status, PublicComponentStatus::Operational);
        assert_eq!(out.components[3].status, PublicComponentStatus::Unknown);
        assert_eq!(out.status, PublicComponentStatus::Outage);
        // Only what the component is now: its uptime history is still what
        // its checks recorded.
        assert_eq!(out.components[0].uptime_percentage, Some(100.0));
    }

    #[test]
    fn paused_or_silent_monitors_are_unknown_and_do_not_drive_overall_status() {
        let mut paused = selection(1, "Paused", None);
        paused.is_active = false;
        let mut data = RefreshData::default();
        data.latest_status.insert(1, "down".to_string());
        data.latest_status.insert(2, "operational".to_string());
        let out = assemble_public_page(
            &page(),
            &[
                paused,
                selection(2, "Web", None),
                selection(3, "Silent", None),
            ],
            &data,
            now(),
        );
        assert_eq!(out.components[0].status, PublicComponentStatus::Unknown);
        assert_eq!(out.components[2].status, PublicComponentStatus::Unknown);
        assert_eq!(out.status, PublicComponentStatus::Operational);
    }

    #[test]
    fn unknown_internal_status_never_surfaces_verbatim() {
        let mut data = RefreshData::default();
        data.latest_status
            .insert(1, "connection refused to 10.0.0.5".to_string());
        let out = assemble_public_page(&page(), &[selection(1, "API", None)], &data, now());
        assert_eq!(out.components[0].status, PublicComponentStatus::Unknown);
        let json = serde_json::to_string(&out).expect("serialize");
        assert!(!json.contains("10.0.0.5"));
    }

    #[test]
    fn incidents_on_unselected_monitors_or_environments_are_excluded() {
        let mut data = RefreshData::default();
        data.incidents.insert(
            7,
            vec![
                incident(10, Some(1), Some(100)), // selected monitor
                incident(11, Some(2), Some(100)), // unselected monitor
                incident(12, None, Some(100)),    // environment of a selected monitor
                incident(13, None, Some(200)),    // environment with no selected monitor
                incident(14, None, None),         // project-wide
                incident(15, Some(1), None),      // selected monitor, but no public update
            ],
        );
        for id in [10, 11, 12, 13, 14] {
            data.updates
                .insert(id, vec![update(id, &format!("public message {id}"))]);
        }
        let out = assemble_public_page(&page(), &[selection(1, "API", Some(100))], &data, now());
        let messages: Vec<&str> = out
            .incidents
            .iter()
            .map(|i| i.updates[0].message.as_str())
            .collect();
        assert_eq!(
            messages,
            vec![
                "public message 10",
                "public message 12",
                "public message 14"
            ]
        );
        assert_eq!(out.incidents[0].affected_components, vec!["API"]);
        assert_eq!(out.incidents[1].affected_components, vec!["API"]);
        assert!(out.incidents[2].affected_components.is_empty());
        // An active major incident lifts an otherwise unknown page to degraded.
        assert_eq!(out.status, PublicComponentStatus::Degraded);
    }

    #[test]
    fn resolved_incident_reports_resolution_time_and_status() {
        let mut data = RefreshData::default();
        let mut resolved = incident(10, None, None);
        resolved.status = "resolved".to_string();
        resolved.resolved_at = Some(now());
        data.incidents.insert(7, vec![resolved]);
        data.updates.insert(10, vec![update(10, "fixed")]);
        // A project-wide incident needs its project on the page.
        let out = assemble_public_page(&page(), &[selection(1, "API", None)], &data, now());
        assert_eq!(out.incidents[0].status, PublicIncidentStatus::Resolved);
        assert!(out.incidents[0].resolved_at.is_some());
        assert_eq!(out.status, PublicComponentStatus::Unknown);
    }

    #[test]
    fn public_json_contains_no_internal_identifiers() {
        let mut data = RefreshData::default();
        data.latest_status.insert(4242, "operational".to_string());
        data.incidents
            .insert(7, vec![incident(9191, Some(4242), Some(5151))]);
        data.updates.insert(9191, vec![update(9191, "all good")]);
        let out = assemble_public_page(
            &page(),
            &[selection(4242, "Checkout", Some(5151))],
            &data,
            now(),
        );
        let json = serde_json::to_string(&out).expect("serialize");
        for forbidden in [
            "4242", "9191", "5151", "\"id\"", "project", "monitor", "slug",
        ] {
            assert!(
                !json.contains(forbidden),
                "public JSON must not contain {forbidden:?}: {json}"
            );
        }
    }

    #[test]
    fn days_carry_latency_check_counts_and_incident_titles() {
        let now = now();
        let today = now.date_naive();
        let yesterday = today - chrono::Days::new(1);
        let mut data = RefreshData::default();
        data.latest_status.insert(1, "operational".to_string());
        data.days.insert(
            1,
            HashMap::from([
                (
                    yesterday,
                    DayCounts {
                        operational: 8,
                        down: 2,
                        latency_sum_ms: 1000,
                        latency_samples: 8,
                        ..Default::default()
                    },
                ),
                (
                    today,
                    DayCounts {
                        operational: 4,
                        latency_sum_ms: 403,
                        latency_samples: 4,
                        ..Default::default()
                    },
                ),
            ]),
        );
        let mut custom = incident(10, Some(1), None);
        custom.public_title = Some("Delayed email delivery".to_string());
        custom.started_at = yesterday.and_hms_opt(23, 0, 0).expect("time").and_utc();
        data.incidents.insert(7, vec![custom]);
        data.updates.insert(10, vec![update(10, "Looking into it")]);

        let out = assemble_public_page(&page(), &[selection(1, "API", None)], &data, now);
        let days = &out.components[0].days;
        let (y, t) = (&days[days.len() - 2], &days[days.len() - 1]);
        assert_eq!(y.avg_response_time_ms, Some(125));
        assert_eq!((y.total_checks, y.failed_checks), (Some(10), Some(2)));
        assert_eq!(y.uptime_percentage, Some(80.0));
        assert_eq!(t.avg_response_time_ms, Some(101));
        // The open incident started yesterday and runs through today.
        assert_eq!(y.incidents, vec!["Delayed email delivery"]);
        assert_eq!(t.incidents, vec!["Delayed email delivery"]);
        assert!(days[days.len() - 3].incidents.is_empty());
        // The latest day with measurements drives the headline number.
        assert_eq!(out.components[0].avg_response_time_ms, Some(101));
        assert_eq!(out.incidents[0].title, "Delayed email delivery");
    }

    #[test]
    fn incident_without_public_title_gets_severity_heading_never_internal_title() {
        let mut data = RefreshData::default();
        data.incidents.insert(7, vec![incident(10, None, None)]);
        data.updates.insert(10, vec![update(10, "public text")]);
        // A project-wide incident needs its project on the page.
        let out = assemble_public_page(&page(), &[selection(1, "API", None)], &data, now());
        assert_eq!(out.incidents[0].title, "Partial outage");
    }

    #[test]
    fn incident_marks_only_the_components_it_affects() {
        let mut data = RefreshData::default();
        data.incidents.insert(7, vec![incident(10, Some(2), None)]);
        data.updates.insert(10, vec![update(10, "web only")]);
        let out = assemble_public_page(
            &page(),
            &[selection(1, "API", None), selection(2, "Web", None)],
            &data,
            now(),
        );
        let today = |c: usize| out.components[c].days.last().map(|d| d.incidents.len());
        assert_eq!(today(0), Some(0));
        assert_eq!(today(1), Some(1));
    }

    #[test]
    fn project_wide_incident_affects_only_that_projects_components() {
        let mut data = RefreshData::default();
        data.incidents.insert(7, vec![incident(10, None, None)]);
        data.updates
            .insert(10, vec![update(10, "project 3 is degraded")]);
        let selections = [
            selection(1, "API", None),
            in_project(selection(2, "Billing", None), 4),
        ];
        let out = assemble_public_page(&page(), &selections, &data, now());
        assert_eq!(out.incidents.len(), 1);
        assert_eq!(out.incidents[0].affected_components, ["API"]);
        let today = |c: usize| out.components[c].days.last().map(|d| d.incidents.len());
        assert_eq!(today(0), Some(1));
        assert_eq!(
            today(1),
            Some(0),
            "another project's component is unaffected"
        );

        // A page showing only that project's components: the incident is
        // about the whole page, so it lists no components.
        let out = assemble_public_page(&page(), &selections[..1], &data, now());
        assert!(out.incidents[0].affected_components.is_empty());
    }

    #[test]
    fn project_wide_incident_of_a_project_not_on_the_page_is_dropped() {
        let mut data = RefreshData::default();
        data.incidents.insert(7, vec![incident(10, None, None)]);
        data.updates.insert(10, vec![update(10, "elsewhere")]);
        let out = assemble_public_page(
            &page(),
            &[in_project(selection(2, "Billing", None), 4)],
            &data,
            now(),
        );
        assert!(out.incidents.is_empty());
    }

    #[test]
    fn components_carry_their_group_name() {
        let mut grouped = selection(1, "API", None);
        grouped.group_name = Some("Temps Cloud".to_string());
        let out = assemble_public_page(
            &page(),
            &[grouped, selection(2, "Docs", None)],
            &RefreshData::default(),
            now(),
        );
        assert_eq!(out.components[0].group.as_deref(), Some("Temps Cloud"));
        assert_eq!(out.components[1].group, None);
    }

    #[test]
    fn resolved_incident_stops_marking_days_after_resolution() {
        let now = now();
        let mut data = RefreshData::default();
        let mut resolved = incident(10, None, None);
        resolved.status = "resolved".to_string();
        resolved.started_at = now - chrono::Duration::days(3);
        resolved.resolved_at = Some(now - chrono::Duration::days(2));
        data.incidents.insert(7, vec![resolved]);
        data.updates.insert(10, vec![update(10, "fixed")]);
        let out = assemble_public_page(&page(), &[selection(1, "API", None)], &data, now);
        let marked: Vec<bool> = out.components[0]
            .days
            .iter()
            .rev()
            .take(5)
            .map(|d| !d.incidents.is_empty())
            .collect();
        assert_eq!(marked, vec![false, false, true, true, false]);
    }

    #[test]
    fn hidden_uptime_and_response_times_are_left_out_of_the_output() {
        let now = now();
        let mut data = RefreshData::default();
        data.days.insert(
            1,
            HashMap::from([(
                now.date_naive(),
                DayCounts {
                    operational: 4,
                    latency_sum_ms: 400,
                    latency_samples: 4,
                    ..Default::default()
                },
            )]),
        );
        let mut hidden = page();
        hidden.show_uptime_percentage = false;
        hidden.show_response_times = false;
        let out = assemble_public_page(&hidden, &[selection(1, "API", None)], &data, now);
        let component = &out.components[0];
        assert_eq!(component.uptime_percentage, None);
        assert_eq!(component.avg_response_time_ms, None);
        let today = component.days.last().expect("today");
        assert_eq!(today.uptime_percentage, None);
        assert_eq!(today.avg_response_time_ms, None);
        // The check counts would give the hidden percentage away.
        assert_eq!(
            (
                today.total_checks,
                today.failed_checks,
                today.degraded_checks
            ),
            (None, None, None)
        );
        let json = serde_json::to_string(&out).expect("public json");
        assert!(!json.contains("\"total_checks\":4"), "{json}");
        // The bar still says how the day went.
        assert_eq!(today.status, PublicDayStatus::Operational);
        assert!(!out.appearance.show_response_times);
    }
}
